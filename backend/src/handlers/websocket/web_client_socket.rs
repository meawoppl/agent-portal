mod claude_stream_redaction;

use super::browser_redaction::{CheckFailed, CheckedRules};
use super::permissions::{handle_permission_response, replay_pending_permission};
use super::replay::replay_history;
use super::session_manager::{outbound::Delivery, DedupVerdict, EnqueueInput, InputDeliveryState};
use super::uploads::{handle_file_upload_chunk, handle_file_upload_start, PendingUpload};
use super::{SessionId, SessionManager, WebClientSender};
use crate::handlers::session_access::is_session_mutator;
use crate::AppState;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket};
use diesel::prelude::*;
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use shared::{ClientToServer, PortalMessage, SendMode, ServerToClient, ServerToProxy};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{error, info, warn};
use uuid::Uuid;

const LINKED_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Only outbound reads may reuse successful authorization. Incoming commands
/// always validate freshly, and the idle timer forces validation even under load.
#[derive(Default)]
struct OutboundAuthorization {
    last_success: Option<std::time::Instant>,
}

impl OutboundAuthorization {
    fn check<E>(
        &mut self,
        now: std::time::Instant,
        force: bool,
        validate: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        if !force
            && self
                .last_success
                .is_some_and(|last| now.duration_since(last) < LINKED_RECHECK_INTERVAL)
        {
            return Ok(());
        }
        // Never retain a success across a failed forced check.
        self.last_success = None;
        validate()?;
        self.last_success = Some(now);
        Ok(())
    }
}

struct BrowserWriter {
    sink: SplitSink<WebSocket, Message>,
    cancel: tokio_util::sync::CancellationToken,
}

impl BrowserWriter {
    async fn send(&mut self, frame: ServerToClient) -> Result<(), ()> {
        let json = serde_json::to_string(&frame).map_err(|_| ())?;
        self.send_json(json.into()).await
    }

    async fn send_json(&mut self, json: Utf8Bytes) -> Result<(), ()> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(()),
            result = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                self.sink.send(Message::Text(json)),
            ) => result.map_err(|_| ())?.map_err(|_| ()),
        }
    }
}

async fn receive_browser_frame(
    reader: &mut SplitStream<WebSocket>,
    lifetime: &mut crate::operational_metrics::SocketLifetime,
) -> Option<Result<ClientToServer, ws_bridge::DecodeError>> {
    while let Some(frame) = reader.next().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                lifetime.reason = crate::operational_metrics::transport_reason(&error);
                return None;
            }
        };
        match frame {
            Message::Text(text) => {
                return Some(serde_json::from_str(text.as_str()).map_err(Into::into))
            }
            Message::Binary(_) => return Some(Err(ws_bridge::DecodeError::UnexpectedBinary)),
            Message::Close(_) => return None,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
    None
}

/// The verified socket binding and typed metadata determine the owner.
/// Raw agent content never chooses whose rules apply.
type OutboundRules = (
    crate::secrets::redaction::Redactor,
    Option<crate::secrets::redaction::Redactor>,
);

async fn with_socket_redaction<T>(
    state: &AppState,
    session: Option<Uuid>,
    sanitize: impl FnOnce(CheckedRules) -> Result<T, crate::errors::AppError>,
) -> Option<T> {
    let checked = match state.browser_redaction.check(&state.db_pool, session).await {
        Ok(checked) => checked,
        Err(CheckFailed::PoolBusy) => {
            warn!(
                "{}: closing browser socket after waiting for a database connection",
                crate::markers::REDACTION_DB_POOL_BUSY
            );
            return None;
        }
        Err(CheckFailed::RulesUnavailable) => {
            log_browser_redaction_failure();
            return None;
        }
    };
    match super::run_blocking(|| sanitize(checked)) {
        Ok(frame) => Some(frame),
        Err(_) => {
            log_browser_redaction_failure();
            None
        }
    }
}

fn log_browser_redaction_failure() {
    warn!(
        "{}: closing browser socket because current content redaction failed",
        crate::markers::SECRET_REDACTION_FAILED
    );
}

fn frame_session(verified_session: Option<Uuid>, frame: &ServerToClient) -> Option<Uuid> {
    match frame {
        ServerToClient::SessionUpdate { session_id, .. } => Some(*session_id),
        _ => verified_session,
    }
}

fn scoped_rules(
    CheckedRules { catalog, owner }: CheckedRules,
    viewer: Uuid,
) -> Option<OutboundRules> {
    let viewer_rules = catalog.scoped_for(viewer);
    let owner_rules = owner
        .filter(|owner| *owner != viewer)
        .map(|owner| catalog.scoped_for(owner));
    let has_rules =
        !viewer_rules.is_empty() || owner_rules.as_ref().is_some_and(|rules| !rules.is_empty());
    has_rules.then_some((viewer_rules, owner_rules))
}

fn redact_outbound(
    frame: &ServerToClient,
    (viewer_rules, owner_rules): OutboundRules,
) -> Result<ServerToClient, crate::errors::AppError> {
    use crate::errors::AppError;
    let mut value = serde_json::to_value(frame)
        .map_err(|_| AppError::ServiceUnavailable("Content redaction unavailable"))?;
    viewer_rules.redact_transport_json(&mut value);
    if let Some(rules) = owner_rules {
        rules.redact_transport_json(&mut value);
    }
    serde_json::from_value(value)
        .map_err(|_| AppError::ServiceUnavailable("Content redaction unavailable"))
}

#[cfg(test)]
fn sanitize_outbound(
    pool: &crate::db::DbPool,
    viewer: Uuid,
    verified_session: Option<Uuid>,
    frame: ServerToClient,
) -> Result<ServerToClient, crate::errors::AppError> {
    let checked = super::browser_redaction::check_single_for_tests(
        pool,
        frame_session(verified_session, &frame),
    )
    .map_err(|_| crate::errors::AppError::ServiceUnavailable("Content redaction unavailable"))?;
    match scoped_rules(checked, viewer) {
        Some(rules) => redact_outbound(&frame, rules),
        None => Ok(frame),
    }
}

fn sanitize_delivery(
    rules: Option<OutboundRules>,
    frame: Delivery<ServerToClient>,
    stream: &mut claude_stream_redaction::Stream,
    binding: Option<(Uuid, Option<Uuid>, i64)>,
) -> Result<Utf8Bytes, crate::errors::AppError> {
    let (frame, json) = match &frame {
        Delivery::Owned(frame) => (frame, None),
        Delivery::Shared { value, json } => (value.as_ref(), Some(json)),
    };
    let redacted;
    let frame = match rules {
        Some(rules) => {
            let replacement = stream.observe(binding, frame, &rules);
            // Check the whole cumulative snapshot against the current scopes.
            // No prior browser frame is needed to validate its text.
            let preview = match frame {
                ServerToClient::Ephemeral { payload } if binding.is_some() => {
                    shared::live_preview::LivePreview::from_payload(payload).map(|mut preview| {
                        preview.text =
                            claude_stream_redaction::checked_snapshot(&preview.text, &rules);
                        ServerToClient::Ephemeral {
                            payload: preview.into_payload(),
                        }
                    })
                }
                _ => None,
            };
            let mut safe = redact_outbound(preview.as_ref().unwrap_or(frame), rules)?;
            replacement.apply(&mut safe);
            redacted = safe;
            &redacted
        }
        None => {
            stream.clear();
            match json {
                Some(json) => return Ok(json.clone()),
                None => frame,
            }
        }
    };
    serde_json::to_string(frame).map(Into::into).map_err(|_| {
        crate::errors::AppError::ServiceUnavailable("Content serialization unavailable")
    })
}

#[cfg(test)]
pub(super) fn sanitize_history(
    pool: &crate::db::DbPool,
    viewer: Uuid,
    session: Option<Uuid>,
    json: String,
) -> Result<String, crate::errors::AppError> {
    let checked =
        super::browser_redaction::check_single_for_tests(pool, session).map_err(|_| {
            crate::errors::AppError::ServiceUnavailable("History redaction unavailable")
        })?;
    redact_history(scoped_rules(checked, viewer), json)
}

fn redact_history(
    rules: Option<OutboundRules>,
    json: String,
) -> Result<String, crate::errors::AppError> {
    use crate::errors::AppError;
    let Some((viewer_rules, owner_rules)) = rules else {
        return Ok(json);
    };
    let error = |_| AppError::ServiceUnavailable("History redaction unavailable");
    let mut value = serde_json::from_str(&json).map_err(error)?;
    viewer_rules.redact_transport_json(&mut value);
    if let Some(rules) = owner_rules {
        rules.redact_transport_json(&mut value);
    }
    serde_json::to_string(&value).map_err(error)
}

#[tracing::instrument(skip_all, fields(user_id = %user_id, session_name, session_id, computer, owner_id))]
pub async fn handle_web_client_socket(
    socket: WebSocket,
    app_state: Arc<AppState>,
    user_id: Uuid,
    linked: Option<crate::handlers::federation::LinkedAuth>,
    browser_consent_until: Option<i64>,
) {
    use crate::operational_metrics::{SocketKind, SocketLifetime};
    let mut lifetime = SocketLifetime::new(SocketKind::Client);
    let session_manager = app_state.session_manager.clone();
    let db_pool = app_state.db_pool.clone();
    let initial_replay_limit = app_state.message_retention_count;
    let (sink, mut ws_receiver) = socket.split();
    let (tx, mut rx) =
        super::session_manager::conn_channel::<ServerToClient>(super::WEB_CLIENT_CHANNEL_CAPACITY);

    lifetime.cancellation_reason = Some(tx.close_reason());
    let queue_cancel = rx.cancellation_token();
    let mut ws_sender = BrowserWriter {
        sink,
        cancel: queue_cancel.clone(),
    };
    let mut dashboard_jobs = tokio::task::JoinSet::new();
    let mut dashboard_ids = std::collections::HashSet::new();
    let mut compatibility_checked = false;
    let mut session_list_updates = false;
    let mut working_group_updates = false;
    let mut pending_replay: Option<tokio::sync::mpsc::Receiver<std::io::Result<String>>> = None;
    let mut session_key: Option<SessionId> = None;
    let mut verified_session_id: Option<Uuid> = None;
    let mut pending_uploads: HashMap<String, PendingUpload> = HashMap::new();

    session_manager.add_user_client_with_progress(user_id, tx.clone());
    // Seed the services monitor so the header shows figures before the
    // first periodic broadcast lands.
    let _ = tx.send(ServerToClient::ServiceStatsUpdate {
        services: crate::service_stats::table_for_user(&app_state, user_id),
    });

    let ctx = WebClientCtx {
        app_state: &app_state,
        session_manager: &session_manager,
        db_pool: &db_pool,
        tx: &tx,
        user_id,
        initial_replay_limit,
        browser_consent_until,
    };

    // Streaming output shares a two-second authorization window per socket;
    // every incoming command still checks live authority. Forced idle checks
    // close revoked sockets even when no traffic is flowing.
    let mut outbound_auth = OutboundAuthorization::default();
    let mut stream_redaction = claude_stream_redaction::Stream::default();
    let mut recheck = tokio::time::interval(LINKED_RECHECK_INTERVAL);
    loop {
        tokio::select! {
            _ = queue_cancel.cancelled() => { lifetime.reason = "server_closed"; break; },
            completed = dashboard_jobs.join_next(), if !dashboard_jobs.is_empty() => {
                if let Some(Ok((request_id, result))) = completed {
                    dashboard_ids.remove(&request_id);
                    if tx.send(ServerToClient::DashboardResult { request_id, result }).is_err() { break; }
                } else {
                    // A failed task has no trustworthy correlated reply. Closing
                    // fails all browser waiters immediately; none are replayed.
                    warn!("Dashboard task failed; closing client socket");
                    break;
                }
            }
            _ = recheck.tick(), if linked.is_some() => {
                if linked.as_ref().is_some_and(|auth| outbound_auth.check(std::time::Instant::now(), true, || auth.authorize(&app_state, shared::api::TokenScope::Read)).is_err()) { lifetime.reason = "auth"; break; }
            }
            replayed = async {
                match pending_replay.as_mut() {
                    Some(replay) => replay.recv().await,
                    None => std::future::pending().await,
                }
            }, if pending_replay.is_some() => {
                match replayed {
                    Some(Ok(msg)) => {
                        if linked.as_ref().is_some_and(|auth| outbound_auth.check(std::time::Instant::now(), false, || auth.authorize(&app_state, shared::api::TokenScope::Read)).is_err()) { lifetime.reason = "auth"; break; }
                        let Some(msg) = with_socket_redaction(&app_state, verified_session_id, |checked| {
                            redact_history(scoped_rules(checked, user_id), msg)
                        }).await else { break; };
                        if ws_sender.send_json(msg.into()).await.is_err() { lifetime.reason = "write_failed"; break; }
                    }
                    Some(Err(error)) => { warn!("History replay failed: {error}"); break; }
                    None => pending_replay = None,
                }
            }
            msg = rx.recv_delivery(), if pending_replay.is_none() => {
                let Some(msg) = msg else { break; };
                let frame = match &msg {
                    Delivery::Owned(value) => value,
                    Delivery::Shared { value, .. } => value.as_ref(),
                };
                if matches!(frame, ServerToClient::SessionListChanged) && !session_list_updates {
                    continue;
                }
                if matches!(frame, ServerToClient::WorkingGroupsChanged) && !working_group_updates {
                    continue;
                }
                if linked.as_ref().is_some_and(|auth| outbound_auth.check(std::time::Instant::now(), false, || auth.authorize(&app_state, shared::api::TokenScope::Read)).is_err()) { lifetime.reason = "auth"; break; }
                let Some(msg) = with_socket_redaction(&app_state, frame_session(verified_session_id, frame), |checked| {
                    let binding = verified_session_id.map(|id| (id, checked.owner, checked.catalog.generation));
                    sanitize_delivery(scoped_rules(checked, user_id), msg, &mut stream_redaction, binding)
                }).await else { break; };
                if ws_sender.send_json(msg).await.is_err() { lifetime.reason = "write_failed"; break; }
            }
            result = receive_browser_frame(&mut ws_receiver, &mut lifetime) => {
                let Some(result) = result else { break; };
                match result {
                    Ok(client_msg) => {
                        let Some(client_msg) = with_socket_redaction(&app_state, None, |checked| {
                            crate::secrets::redaction::sanitize_for_user(&checked.catalog.scoped_for(user_id), client_msg)
                        }).await else { break; };
                        if linked.as_ref().is_some_and(|auth| auth.authorize(&app_state, crate::handlers::federation::message_scope(&client_msg)).is_err()) { lifetime.reason = "auth"; break; }
                        // Negotiate inline: a rejection must reach the socket before
                        // closing, and no later pipelined mutation may dispatch.
                        let version = match &client_msg {
                            ClientToServer::Hello { protocol_version, .. } => Some(Some(*protocol_version)),
                            ClientToServer::Register(fields) => Some(fields.protocol_version),
                            // An old dashboard can start without Register or Hello.
                            // Treat that as v1, never as whichever major is current.
                            _ if !compatibility_checked => Some(None),
                            _ => None,
                        };
                        if let Some(version) = version {
                            let error = shared::protocol::check_protocol_version(version, "browser").err();
                            compatibility_checked = error.is_none();
                            if let ClientToServer::Hello { capabilities, .. } = &client_msg {
                                let rejected = error.is_some();
                                session_list_updates = capabilities.iter().any(|cap| cap == shared::protocol::CLIENT_CAPABILITY_SESSION_LIST);
                                working_group_updates = capabilities.iter().any(|cap| cap == shared::protocol::CLIENT_CAPABILITY_WORKING_GROUPS);
                                if ws_sender.send(ServerToClient::HelloAck {
                                    protocol_version: shared::protocol::PROTOCOL_VERSION,
                                    success: !rejected,
                                    error,
                                }).await.is_err() || rejected { break; }
                                if session_list_updates && tx.send(ServerToClient::SessionListChanged).is_err() {
                                    break;
                                }
                                continue;
                            }
                            if let Some(message) = error {
                                // Legacy browsers know Error, not HelloAck. Keep the
                                // rejection decodable even across a future major bump.
                                let _ = ws_sender.send(ServerToClient::Error { message }).await;
                                break;
                            }
                        }
                        if let ClientToServer::Dashboard { request_id, request } = client_msg {
                            // Linked grants currently exclude host administration on REST;
                            // a socket must not bypass that narrower allow-list.
                            let error = if linked.is_some() {
                                Some((403, "Host management requires the home account"))
                            } else if dashboard_ids.contains(&request_id) {
                                Some((409, "Request id is already in flight"))
                            } else if dashboard_jobs.len() >= 32 {
                                Some((429, "Too many pending dashboard requests"))
                            } else { None };
                            if let Some((status, message)) = error {
                                if tx.send(ServerToClient::DashboardResult { request_id, result: Err(shared::api::DashboardError { status, message: message.into() }) }).is_err() { break; }
                            } else {
                                dashboard_ids.insert(request_id);
                                let state = app_state.clone();
                                dashboard_jobs.spawn(async move {
                                    let result = crate::handlers::dashboard_rpc::execute(state, user_id, request).await;
                                    (request_id, result)
                                });
                            }
                            continue;
                        }
                        // Message handling checks out pooled connections; see `run_blocking`.
                        if super::run_blocking(|| handle_web_client_message(client_msg, ctx, &mut session_key, &mut verified_session_id, &mut pending_uploads, &mut pending_replay)) { break; }
                    }
                    Err(e) => { warn!("WebSocket decode error: {}", e); }
                }
            }
        }
    }

    lifetime.session_id = verified_session_id;

    // Eagerly drop this connection's senders from the presence registries.
    // All exit paths of the loop above (client close, decode-fatal break,
    // access-denied replace) funnel through here, so presence never retains
    // a dead sender — push-notification suppression depends on that
    // (docs/MOBILE_APPS_PLAN.md §8.2). The lazy prune in `fanout_to_clients`
    // remains as a backstop for the send-failure path.
    session_manager.remove_user_client(&user_id, &tx);
    if let Some(ref key) = session_key {
        session_manager.remove_web_client(key, &tx);
    }
}

/// Shared per-connection context for the web-client message handlers below.
/// Bundled so the handler signatures stay under the argument-count lint;
/// `Copy` so dispatch arms can pass it down freely. The three `&mut`
/// connection states stay as separate params — they are per-message
/// mutable borrows, not shared context.
#[derive(Clone, Copy)]
struct WebClientCtx<'a> {
    app_state: &'a AppState,
    session_manager: &'a SessionManager,
    db_pool: &'a crate::db::DbPool,
    tx: &'a WebClientSender,
    user_id: Uuid,
    initial_replay_limit: i64,
    browser_consent_until: Option<i64>,
}

/// Refuse a viewer's mutation with a reply the browser shows. A silent drop
/// leaves its UI waiting on an answer that never comes (a prompt held for its
/// uploads, a permission dialog that closed as if answered).
fn reject_viewer(tx: &WebClientSender, user_id: Uuid, session_id: Uuid, action: &str) {
    warn!("Viewer-role user {user_id} attempted to {action} on session {session_id}");
    let _ = tx.send(ServerToClient::Error {
        message: format!("You don't have permission to {action} in this session"),
    });
}

/// Returns true if the connection should be closed
fn handle_web_client_message(
    client_msg: ClientToServer,
    ctx: WebClientCtx<'_>,
    session_key: &mut Option<SessionId>,
    verified_session_id: &mut Option<Uuid>,
    pending_uploads: &mut HashMap<String, PendingUpload>,
    pending_replay: &mut Option<tokio::sync::mpsc::Receiver<std::io::Result<String>>>,
) -> bool {
    let WebClientCtx {
        app_state,
        session_manager,
        db_pool,
        tx,
        user_id,
        ..
    } = ctx;
    match client_msg {
        ClientToServer::Dashboard { .. } => false, // handled asynchronously by the socket
        // Consumed by the socket handshake before command dispatch.
        ClientToServer::Hello { .. } => false,
        ClientToServer::Register(shared::RegisterFields {
            session_id,
            session_name,
            replay_after,
            ..
        }) => handle_web_register(
            ctx,
            session_id,
            &session_name,
            replay_after,
            session_key,
            verified_session_id,
            pending_replay,
        ),
        ClientToServer::AgentInput {
            content,
            send_mode,
            reasoning_effort,
            client_msg_id,
        } => {
            let (Some(key), Some(session_id)) = (session_key.as_ref(), *verified_session_id) else {
                reject_input(
                    tx,
                    client_msg_id,
                    "Register this session before sending input.",
                );
                return false;
            };
            // Check every mutation so revocations take effect on open sockets.
            if let Err(error) = app_state.conn().and_then(|mut conn| {
                crate::handlers::session_access::verify_session_mutator(
                    &mut conn, session_id, user_id,
                )
            }) {
                let reason = match error {
                    crate::errors::AppError::NotFound(_) | crate::errors::AppError::Forbidden =>
                        "You don't have permission to send input to this session",
                    _ => "Input was not sent: the session database is temporarily unavailable. Retry shortly.",
                };
                reject_input(tx, client_msg_id, reason);
                return false;
            }
            // Idempotency gate (#1236): the outbox resends everything unacked
            // after a reconnect, so a resent id may already be tracked. Known
            // terminal → re-emit the terminal stage (idempotent ack) and stop;
            // known in-flight → drop the duplicate (the original's acks will
            // arrive); new → recorded in-flight, proceed.
            if let Some(id) = client_msg_id {
                let verdict = match session_manager.check_and_record_input(session_id, id) {
                    // The in-memory tracker is empty after a backend restart;
                    // a pending_inputs row with this id proves the original
                    // was already accepted for delivery.
                    DedupVerdict::New => match pending_input_exists(db_pool, session_id, id) {
                        Ok(false) => DedupVerdict::New,
                        Ok(true) => DedupVerdict::Duplicate(InputDeliveryState::InFlight),
                        Err(_) => {
                            // The original may already be durable. Refuse a second dispatch.
                            session_manager.record_input_terminal(
                                session_id,
                                id,
                                InputDeliveryState::Failed,
                            );
                            reject_input(tx, Some(id), "Could not verify prior delivery. Check the transcript before retrying.");
                            return false;
                        }
                    },
                    v => v,
                };
                match verdict {
                    DedupVerdict::New => {}
                    DedupVerdict::Duplicate(InputDeliveryState::InFlight) => return false,
                    DedupVerdict::Duplicate(InputDeliveryState::Accepted) => {
                        let _ = tx.send(ServerToClient::InputProgress {
                            client_msg_id: id,
                            stage: shared::InputDeliveryStage::AgentAccepted,
                            message: None,
                            queued: false,
                        });
                        return false;
                    }
                    DedupVerdict::Duplicate(InputDeliveryState::Failed) => {
                        let _ = tx.send(ServerToClient::InputProgress {
                            client_msg_id: id,
                            stage: shared::InputDeliveryStage::Failed,
                            message: Some("delivery previously failed".to_string()),
                            queued: false,
                        });
                        return false;
                    }
                }
            }
            handle_web_input(
                ctx,
                key,
                session_id,
                WebInput {
                    content,
                    send_mode,
                    reasoning_effort,
                    client_msg_id,
                },
                user_id,
            );
            false
        }
        ClientToServer::FileUploadStart(shared::FileUploadStartFields {
            upload_id,
            filename,
            content_type,
            total_chunks,
            total_size,
            disposition,
        }) => {
            // File uploads end up as `ClaudeInput` on the proxy side — they're
            // mutations too, gate them on editor/owner role.
            if let Some(session_id) = *verified_session_id {
                if !is_session_mutator(app_state, session_id, user_id) {
                    warn!("Viewer-role user {user_id} attempted FileUploadStart on session {session_id}");
                    super::uploads::send_upload_failure(tx, upload_id, "permission denied");
                    return false;
                }
            }
            handle_file_upload_start(
                session_manager,
                session_key,
                tx,
                pending_uploads,
                upload_id,
                filename,
                content_type,
                total_chunks,
                total_size,
                app_state.max_image_mb,
                disposition,
            );
            false
        }
        ClientToServer::FileUploadChunk(shared::FileUploadChunkFields {
            upload_id,
            chunk_index,
            data,
        }) => {
            if let Some(session_id) = *verified_session_id {
                if !is_session_mutator(app_state, session_id, user_id) {
                    warn!("Viewer-role user {user_id} attempted FileUploadChunk on session {session_id}");
                    // Demoted mid-upload: drop what was received, and answer
                    // once, so the browser stops waiting on it.
                    if pending_uploads.remove(&upload_id).is_some() {
                        super::uploads::send_upload_failure(tx, upload_id, "permission denied");
                    }
                    return false;
                }
            }
            handle_file_upload_chunk(
                session_manager,
                session_key,
                tx,
                pending_uploads,
                upload_id,
                chunk_index,
                data,
            );
            false
        }
        msg @ (ClientToServer::PermissionResponse(_)
        | ClientToServer::ManagedPermissionResponse { .. }) => {
            use super::permissions::BrowserDecision;
            let (Some(key), Some(session_id)) = (session_key.as_ref(), *verified_session_id) else {
                return false;
            };
            if !is_session_mutator(app_state, session_id, user_id) {
                reject_viewer(tx, user_id, session_id, "answer permission requests");
                return false;
            }
            let answer = match msg {
                ClientToServer::PermissionResponse(fields) => BrowserDecision::Ordinary(fields),
                ClientToServer::ManagedPermissionResponse {
                    request_id,
                    decision,
                } if ctx
                    .browser_consent_until
                    .is_some_and(|expires| chrono::Utc::now().timestamp() < expires)
                    && app_state.managed_human_checkpoints =>
                {
                    BrowserDecision::Human {
                        checkpoint: request_id,
                        decision,
                    }
                }
                _ => {
                    let _ = tx.send(ServerToClient::Error { message: "Open the home portal in a signed-in browser to answer this managed checkpoint".into() });
                    return false;
                }
            };
            match handle_permission_response(
                session_manager,
                key,
                session_id,
                db_pool,
                user_id,
                answer,
            ) {
                Ok(true) => (),
                Ok(false) => {
                    let _ = tx.send(ServerToClient::Error {
                        message: "This permission request is no longer active".into(),
                    });
                }
                Err(e) => {
                    warn!("Permission decision could not commit for {session_id}: {e:?}");
                    let _ = tx.send(ServerToClient::Error {
                        message: "The permission decision could not be recorded".into(),
                    });
                }
            }
            false
        }
        ClientToServer::Interrupt => {
            if let Some(ref key) = session_key {
                // Interrupt cancels the in-flight model turn — a mutation.
                if let Some(session_id) = *verified_session_id {
                    if !is_session_mutator(app_state, session_id, user_id) {
                        reject_viewer(tx, user_id, session_id, "stop the agent");
                        return false;
                    }
                }
                info!("Web client sending interrupt to session");
                session_manager.send_to_session(key, ServerToProxy::Interrupt);
            } else {
                warn!("Web client tried to send Interrupt without registered session");
            }
            false
        }
        ClientToServer::ScheduleLimitContinuation { continuation_id } => {
            if let Some(session_id) = *verified_session_id {
                if !is_session_mutator(app_state, session_id, user_id) {
                    // Settles this tab's "Scheduling..." button; the
                    // continuation itself is untouched for everyone else.
                    let _ = tx.send(ServerToClient::ContinuationStatus {
                        continuation_id,
                        status: "failed".to_string(),
                        message: Some("permission denied".to_string()),
                    });
                    reject_viewer(tx, user_id, session_id, "schedule a continuation");
                    return false;
                }
                super::continuations::schedule_limit_continuation(
                    app_state,
                    session_manager,
                    user_id,
                    session_id,
                    continuation_id,
                );
            } else {
                warn!("Web client tried to schedule continuation without verified session");
            }
            false
        }
    }
}

/// Handle web client registration. Returns true if the connection should be closed.
fn handle_web_register(
    ctx: WebClientCtx<'_>,
    session_id: Uuid,
    session_name: &str,
    replay_after: Option<String>,
    session_key: &mut Option<SessionId>,
    verified_session_id: &mut Option<Uuid>,
    pending_replay: &mut Option<tokio::sync::mpsc::Receiver<std::io::Result<String>>>,
) -> bool {
    // A socket owns exactly one replay/presence registration. Re-registering
    // would orphan the previous subscription and its replay producer.
    if session_key.is_some() {
        return true;
    }
    let WebClientCtx {
        app_state,
        session_manager,
        db_pool,
        tx,
        user_id,
        initial_replay_limit,
        ..
    } = ctx;
    let access = app_state.conn().and_then(|mut conn| {
        crate::handlers::session_access::verify_session_reader(&mut conn, session_id, user_id)
    });
    match access {
        Ok(_session) => {
            if let Ok(mut conn) = db_pool.get() {
                crate::log_context::record_session(&mut conn, session_id);
            }
            let key = SessionId::new(session_id.to_string());
            *session_key = Some(key.clone());
            *verified_session_id = Some(session_id);

            session_manager.add_web_client_with_progress(session_id, tx.clone());
            info!(
                "Web client connected to session: {} ({}) for user {}",
                session_name, session_id, user_id
            );

            *pending_replay = Some(replay_history(
                db_pool,
                session_id,
                replay_after,
                initial_replay_limit,
            ));
            replay_pending_permission(session_manager, &key, db_pool, session_id, tx);
            false
        }
        Err(e) => {
            warn!(
                "User {} attempted to access session {} they don't own: {:?}",
                user_id, session_id, e
            );
            let _ = tx.send(ServerToClient::Error {
                message: "Access denied: you don't own this session".to_string(),
            });
            true // close connection
        }
    }
}

/// DB backstop for the idempotency gate (#1236): the in-memory tracker dies
/// with the backend, but an undelivered original leaves a `pending_inputs`
/// row carrying its `client_msg_id`. Errors read as "not found" — a dup
/// slipping through on a DB blip is the at-least-once side of the contract.
fn pending_input_exists(
    db_pool: &crate::db::DbPool,
    session_id: Uuid,
    client_msg_id: Uuid,
) -> Result<bool, crate::errors::AppError> {
    use crate::schema::pending_inputs;
    let mut conn = db_pool.get()?;
    diesel::select(diesel::dsl::exists(
        pending_inputs::table
            .filter(pending_inputs::session_id.eq(session_id))
            .filter(pending_inputs::client_msg_id.eq(client_msg_id)),
    ))
    .get_result::<bool>(&mut conn)
    .map_err(Into::into)
}

fn reject_input(tx: &WebClientSender, client_msg_id: Option<Uuid>, reason: &str) {
    let frame = match client_msg_id {
        Some(id) => ServerToClient::InputProgress {
            client_msg_id: id,
            stage: shared::InputDeliveryStage::Failed,
            message: Some(reason.into()),
            queued: false,
        },
        None => ServerToClient::Error {
            message: reason.into(),
        },
    };
    let _ = tx.send(frame);
}

struct WebInput {
    content: serde_json::Value,
    send_mode: Option<SendMode>,
    reasoning_effort: Option<shared::ReasoningEffort>,
    client_msg_id: Option<Uuid>,
}

fn handle_web_input(
    ctx: WebClientCtx<'_>,
    key: &SessionId,
    session_id: Uuid,
    input: WebInput,
    user_id: Uuid,
) {
    let WebClientCtx {
        session_manager,
        db_pool,
        ..
    } = ctx;
    // Track who sent this input so we can attribute the echoed user message
    if let Ok(mut conn) = db_pool.get() {
        let display_name: String = crate::handlers::helpers::user_display_name(&mut conn, user_id)
            .unwrap_or_else(|| "Unknown".to_string());
        session_manager.set_last_input_sender(session_id, user_id, display_name);
    }

    // For slash commands, broadcast a portal message so the user sees feedback
    if let serde_json::Value::String(text) = &input.content {
        if text.starts_with('/') {
            let portal = PortalMessage::text(format!("`{}`", text));

            // Look up session once so the broadcast and DB insert share the
            // same agent_type (the session row is the source of truth here —
            // these messages don't originate from a proxy emission).
            let session = db_pool.get().ok().and_then(|mut conn| {
                use crate::schema::sessions;
                sessions::table
                    .find(session_id)
                    .first::<crate::models::Session>(&mut conn)
                    .ok()
            });

            let agent_type = session
                .as_ref()
                .and_then(|s| s.agent_type.parse::<shared::AgentType>().ok())
                .unwrap_or_default();

            // Insert first so the broadcast's `meta` carries the server-assigned
            // `created_at` (closes #784 — same fix as handle_agent_output).
            // Typed portal sidecar for the broadcast (source = Portal), so the
            // meta-only frontend gets created_at + source (#portal-meta).
            let mut broadcast_meta: Option<shared::PortalMeta> = None;
            if let (Some(session), Ok(mut conn)) = (session.as_ref(), db_pool.get()) {
                let new_message = crate::models::NewMessage {
                    session_id,
                    role: "portal".to_string(),
                    content: serde_json::to_string(&portal.to_json()).unwrap_or_default(),
                    user_id,
                    agent_type: session.agent_type.clone(),
                    provenance_kind: None,
                    provenance_session_id: None,
                    provenance_agent_type: None,
                };
                match crate::secrets::redaction::insert_message(&mut conn, new_message) {
                    Ok(inserted) => {
                        broadcast_meta = Some(inserted.portal_meta(None));
                    }
                    Err(_) => {
                        error!(
                            "{}: portal row could not commit",
                            crate::markers::SECRET_REDACTION_FAILED
                        );
                    }
                }
            }

            session_manager.broadcast_to_web_clients(
                key,
                ServerToClient::AgentOutput {
                    content: portal.to_json(),
                    agent_type,
                    meta: broadcast_meta,
                },
            );
        }
    }

    // Commit sequence and pending row before acknowledging acceptance, shared with the
    // agent-messaging send path (see SessionManager::enqueue_input).
    let client_msg_id = input.client_msg_id;
    let outcome = session_manager.enqueue_input(
        db_pool,
        key,
        session_id,
        EnqueueInput {
            content: input.content,
            send_mode: input.send_mode,
            reasoning_effort: input.reasoning_effort,
            client_msg_id,
        },
    );
    if !outcome.durable {
        if let Some(id) = client_msg_id {
            session_manager.record_input_terminal(session_id, id, InputDeliveryState::Failed);
        }
        reject_input(
            ctx.tx,
            client_msg_id,
            "Input was not sent: secure persistence is temporarily unavailable. Retry shortly.",
        );
        return;
    }
    if let Some(id) = client_msg_id {
        tracing::debug!(%session_id, client_msg_id = %id, seq = outcome.seq, live = outcome.live, "browser input committed");
        let _ = ctx.tx.send(ServerToClient::InputProgress {
            client_msg_id: id,
            stage: shared::InputDeliveryStage::ServerReceived,
            message: None,
            queued: !outcome.live,
        });
    }
}

#[cfg(test)]
mod outbound_authorization_tests {
    use super::*;

    #[test]
    fn streaming_reuses_success_but_expiry_and_idle_force_validation() {
        let mut cache = OutboundAuthorization::default();
        let start = std::time::Instant::now();
        let calls = std::cell::Cell::new(0);
        let validate = || {
            calls.set(calls.get() + 1);
            Ok::<_, ()>(())
        };
        for _ in 0..1000 {
            cache.check(start, false, validate).unwrap();
        }
        assert_eq!(calls.get(), 1);
        cache
            .check(start + LINKED_RECHECK_INTERVAL, false, validate)
            .unwrap();
        assert_eq!(calls.get(), 2);
        cache
            .check(start + LINKED_RECHECK_INTERVAL, true, validate)
            .unwrap();
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn failed_forced_check_invalidates_previous_success() {
        let mut cache = OutboundAuthorization::default();
        let now = std::time::Instant::now();
        cache.check(now, false, || Ok::<_, ()>(())).unwrap();
        assert!(cache.check(now, true, || Err(())).is_err());
        assert!(cache.check(now, false, || Err(())).is_err());
    }
}

#[cfg(test)]
mod viewer_rejection_tests {
    use super::*;
    use crate::models::NewSessionMember;
    use crate::schema::session_members;
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

    fn send(
        state: &AppState,
        tx: &WebClientSender,
        user_id: Uuid,
        session: Uuid,
        uploads: &mut HashMap<String, PendingUpload>,
        message: ClientToServer,
    ) {
        let ctx = WebClientCtx {
            app_state: state,
            session_manager: &state.session_manager,
            db_pool: &state.db_pool,
            tx,
            user_id,
            initial_replay_limit: 0,
            browser_consent_until: None,
        };
        handle_web_client_message(
            message,
            ctx,
            &mut Some(SessionId::from(session.to_string())),
            &mut Some(session),
            uploads,
            &mut None,
        );
    }

    #[test]
    fn managed_decisions_require_home_browser_credentials_and_enabled_server() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "checkpoint-actor");
        let session = insert_session(&mut conn, owner.id, "checkpoint-browser");
        let mut state = test_app_state(pool);
        for (expiry, enabled) in [(None, true), (Some(i64::MAX), false), (Some(0), true)] {
            state.managed_human_checkpoints = enabled;
            let (tx, mut rx) = super::super::session_manager::conn_channel(8);
            let ctx = WebClientCtx {
                app_state: &state,
                session_manager: &state.session_manager,
                db_pool: &state.db_pool,
                tx: &tx,
                user_id: owner.id,
                initial_replay_limit: 0,
                browser_consent_until: expiry,
            };
            handle_web_client_message(
                ClientToServer::ManagedPermissionResponse {
                    request_id: Uuid::new_v4().to_string(),
                    decision: shared::HumanDecision::Allow,
                },
                ctx,
                &mut Some(SessionId::from(session.id.to_string())),
                &mut Some(session.id),
                &mut HashMap::new(),
                &mut None,
            );
            assert!(
                matches!(rx.try_recv().unwrap(), ServerToClient::Error {message} if message.contains("signed-in browser"))
            );
        }
    }

    fn start(upload_id: &str) -> ClientToServer {
        ClientToServer::FileUploadStart(shared::FileUploadStartFields {
            upload_id: upload_id.into(),
            filename: "notes.txt".into(),
            content_type: "text/plain".into(),
            total_chunks: 2,
            total_size: 10,
            disposition: shared::FileUploadDisposition::Workspace,
        })
    }

    fn chunk(upload_id: &str) -> ClientToServer {
        ClientToServer::FileUploadChunk(shared::FileUploadChunkFields {
            upload_id: upload_id.into(),
            chunk_index: 0,
            data: "aGVsbG8=".into(),
        })
    }

    fn upload_failure(message: ServerToClient) -> (String, Option<String>) {
        match message {
            ServerToClient::FileUploadResult(result) => {
                assert!(!result.success);
                (result.upload_id, result.error)
            }
            other => panic!("expected an upload failure, got {other:?}"),
        }
    }

    fn refusal(message: ServerToClient) -> String {
        match message {
            ServerToClient::Error { message } => message,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    /// A member demoted to viewer gets an answer for every refused mutation,
    /// on their own socket only, and a refused chunk drops only their own
    /// upload.
    #[test]
    fn demoted_member_gets_a_reply_for_every_refused_mutation() {
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "viewer-reject-owner");
        let editor = insert_user(&mut conn, "viewer-reject-editor");
        let session = insert_session(&mut conn, owner.id, "viewer-reject");
        diesel::insert_into(session_members::table)
            .values(NewSessionMember {
                session_id: session.id,
                user_id: editor.id,
                role: "editor".into(),
            })
            .execute(&mut conn)
            .unwrap();
        let (proxy_tx, mut proxy_rx) = super::super::conn_channel(64);
        state.session_manager.register_session(
            SessionId::from(session.id.to_string()),
            proxy_tx,
            tokio_util::sync::CancellationToken::new(),
        );
        let (tx, mut rx) = super::super::conn_channel(64);
        let (owner_tx, mut owner_rx) = super::super::conn_channel(64);
        state
            .session_manager
            .add_web_client(SessionId::from(session.id.to_string()), owner_tx);
        let mut uploads = HashMap::new();
        // Another member's connection, holding an upload with the same id.
        let mut owner_uploads = HashMap::new();
        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            start("u1"),
        );
        send(
            &state,
            &tx,
            owner.id,
            session.id,
            &mut owner_uploads,
            start("u1"),
        );
        assert!(uploads.contains_key("u1") && owner_uploads.contains_key("u1"));
        while proxy_rx.try_recv().is_ok() {}

        diesel::update(session_members::table)
            .filter(session_members::session_id.eq(session.id))
            .filter(session_members::user_id.eq(editor.id))
            .set(session_members::role.eq("viewer"))
            .execute(&mut conn)
            .unwrap();

        // Mid-upload: the partial upload is dropped and answered once.
        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            chunk("u1"),
        );
        assert_eq!(
            upload_failure(rx.try_recv().unwrap()),
            ("u1".into(), Some("permission denied".into()))
        );
        assert!(uploads.is_empty());
        assert!(owner_uploads.contains_key("u1"));
        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            chunk("u1"),
        );
        // A guessed id names nothing on this connection: nothing to answer.
        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            chunk("someone-else"),
        );
        assert!(rx.try_recv().is_err());

        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            start("u2"),
        );
        assert_eq!(upload_failure(rx.try_recv().unwrap()).0, "u2");

        let answer = ClientToServer::PermissionResponse(shared::PermissionResponseFields {
            request_id: "r1".into(),
            allow: true,
            input: None,
            permissions: Vec::new(),
            reason: None,
        });
        send(&state, &tx, editor.id, session.id, &mut uploads, answer);
        assert!(refusal(rx.try_recv().unwrap()).contains("answer permission requests"));

        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            ClientToServer::Interrupt,
        );
        assert!(refusal(rx.try_recv().unwrap()).contains("stop the agent"));

        let continuation_id = Uuid::new_v4();
        send(
            &state,
            &tx,
            editor.id,
            session.id,
            &mut uploads,
            ClientToServer::ScheduleLimitContinuation { continuation_id },
        );
        match rx.try_recv().unwrap() {
            ServerToClient::ContinuationStatus {
                continuation_id: id,
                status,
                ..
            } => assert_eq!((id, status.as_str()), (continuation_id, "failed")),
            other => panic!("expected a continuation status, got {other:?}"),
        }
        assert!(refusal(rx.try_recv().unwrap()).contains("schedule a continuation"));

        // Nothing reached the agent, and no other member heard about it.
        assert!(proxy_rx.try_recv().is_err());
        assert!(owner_rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod queued_input_tests {
    use super::*;
    use crate::models::NewPendingInput;
    use crate::schema::{pending_inputs, sessions};
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

    fn send_input(
        state: &AppState,
        tx: &WebClientSender,
        user_id: Uuid,
        session: Uuid,
        client_msg_id: Uuid,
    ) {
        let ctx = WebClientCtx {
            app_state: state,
            session_manager: &state.session_manager,
            db_pool: &state.db_pool,
            tx,
            user_id,
            initial_replay_limit: 0,
            browser_consent_until: None,
        };
        handle_web_client_message(
            ClientToServer::AgentInput {
                content: serde_json::json!("while you were away"),
                send_mode: None,
                reasoning_effort: None,
                client_msg_id: Some(client_msg_id),
            },
            ctx,
            &mut Some(SessionId::from(session.to_string())),
            &mut Some(session),
            &mut HashMap::new(),
            &mut None,
        );
    }

    /// The stages the sender saw for one input, with whether each was queued.
    fn stages(
        rx: &mut crate::handlers::websocket::ConnReceiver<ServerToClient>,
    ) -> Vec<(shared::InputDeliveryStage, bool)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|frame| match frame {
                ServerToClient::InputProgress { stage, queued, .. } => Some((stage, queued)),
                _ => None,
            })
            .collect()
    }

    /// With the agent offline, an input says it is queued only once it is
    /// durably stored; a row that fails to persist after a valid sequence
    /// bump never claims it.
    #[test]
    fn offline_input_is_queued_only_when_durably_stored() {
        use shared::InputDeliveryStage::{Failed, ServerReceived};
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "queued-owner");
        let session = insert_session(&mut conn, owner.id, "queued");
        let (tx, mut rx) = super::super::conn_channel(64);
        let (other_tx, mut other_rx) = super::super::conn_channel(64);
        state
            .session_manager
            .add_web_client(SessionId::from(session.id.to_string()), other_tx);

        send_input(&state, &tx, owner.id, session.id, Uuid::new_v4());
        assert_eq!(stages(&mut rx), [(ServerReceived, true)]);
        // The queued notice is the sender's alone.
        assert!(!std::iter::from_fn(|| other_rx.try_recv().ok())
            .any(|frame| matches!(frame, ServerToClient::InputProgress { queued: true, .. })));

        // Occupy the next sequence: a conflicting insert must roll back its
        // sequence bump and explicitly reject the input, never claim delivery.
        let next: i64 = sessions::table
            .find(session.id)
            .select(sessions::input_seq)
            .first(&mut conn)
            .unwrap();
        diesel::insert_into(pending_inputs::table)
            .values(NewPendingInput {
                session_id: session.id,
                seq_num: next + 1,
                content: "\"squatter\"".into(),
                send_mode: "normal".into(),
                client_msg_id: None,
                reasoning_effort: None,
            })
            .execute(&mut conn)
            .unwrap();
        let rejected_id = Uuid::new_v4();
        send_input(&state, &tx, owner.id, session.id, rejected_id);
        assert_eq!(stages(&mut rx), [(Failed, false)]);
        // A reconnect that missed the rejection must receive a terminal
        // verdict rather than leave the browser outbox waiting forever.
        send_input(&state, &tx, owner.id, session.id, rejected_id);
        assert_eq!(stages(&mut rx), [(Failed, false)]);
        assert_eq!(
            sessions::table
                .find(session.id)
                .select(sessions::input_seq)
                .first::<i64>(&mut conn)
                .unwrap(),
            next
        );
        assert_eq!(
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(session.id))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            2
        );
        assert_eq!(
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(session.id))
                .filter(pending_inputs::client_msg_id.eq(Some(rejected_id)))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            0
        );
    }
    #[test]
    fn sequence_overflow_rejects_the_matching_input_without_dispatch() {
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "sequence-fault");
        let session = insert_session(&mut conn, owner.id, "sequence-fault");
        diesel::update(sessions::table.find(session.id))
            .set(sessions::input_seq.eq(i64::MAX))
            .execute(&mut conn)
            .unwrap();
        let (tx, mut rx) = super::super::conn_channel(8);
        let id = Uuid::new_v4();
        send_input(&state, &tx, owner.id, session.id, id);
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::InputProgress {client_msg_id, stage: shared::InputDeliveryStage::Failed, ..} if client_msg_id == id)
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(session.id))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            0
        );
    }

    #[test]
    fn exhausted_pool_returns_correlated_failure() {
        use diesel::r2d2::{ConnectionManager, Pool};
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let pool = Pool::builder()
            .max_size(1)
            .connection_timeout(std::time::Duration::from_millis(250))
            .build(ConnectionManager::<PgConnection>::new(url))
            .unwrap();
        let state = test_app_state(pool.into());
        let _held = state.conn().unwrap();
        let (tx, mut rx) = super::super::conn_channel(8);
        let id = Uuid::new_v4();
        send_input(&state, &tx, Uuid::new_v4(), Uuid::new_v4(), id);
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::InputProgress {client_msg_id, stage: shared::InputDeliveryStage::Failed, message:Some(reason), ..} if client_msg_id == id && reason.contains("temporarily unavailable"))
        );
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod owner_redaction_tests {
    use super::*;
    use crate::handlers::secrets::tests::Database;
    use crate::secrets::redaction::{RedactionRuntime, MASK};
    use shared::api::SecretValue;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_redaction_waits_for_pool_and_still_rejects_stale_rules() {
        use axum::{extract::ws::WebSocketUpgrade, routing::get, Router};
        use std::time::Duration;

        let Some(db) = Database::new() else {
            return;
        };
        let state = Arc::new(crate::test_support::test_app_state(db.pool.clone()));
        let viewer = Uuid::new_v4();
        let socket_state = state.clone();
        let router = Router::new().route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let state = socket_state.clone();
                async move {
                    ws.on_upgrade(move |socket| {
                        handle_web_client_socket(socket, state, viewer, None, None)
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut browser, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .unwrap();

        let deadline = Duration::from_secs(5);
        for expected in ["SessionProgressReset", "ServiceStatsUpdate"] {
            let frame = tokio::time::timeout(deadline, browser.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()
                    ["type"],
                expected
            );
        }

        let held: Vec<_> = (0..db.pool.max_size())
            .map(|_| db.pool.get().unwrap())
            .collect();
        let diagnostic = || ServerToClient::Error {
            message: "queued during checkout pressure".into(),
        };
        state
            .session_manager
            .broadcast_to_user(&viewer, diagnostic());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), browser.next())
                .await
                .is_err(),
            "the socket should wait for a checkout"
        );
        drop(held);

        let frame = tokio::time::timeout(deadline, browser.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<ServerToClient>(frame.to_text().unwrap()).unwrap(),
            ServerToClient::Error { message } if message == "queued during checkout pressure"
        ));

        use crate::schema::secrets_generation as generation;
        diesel::update(generation::table.find(1i16))
            .set(generation::generation.eq(1i64))
            .execute(&mut db.pool.get().unwrap())
            .unwrap();
        state
            .session_manager
            .broadcast_to_user(&viewer, diagnostic());
        let next = tokio::time::timeout(deadline, browser.next())
            .await
            .expect("the socket must fail closed without current rules");
        assert!(!matches!(next, Some(Ok(frame)) if frame.is_text()));
        server.abort();
    }

    #[test]
    fn outbound_uses_verified_owner_and_viewer_but_never_nested_agent_session_ids() {
        let Some(db) = Database::new() else {
            return;
        };
        let mut conn = db.pool.get().unwrap();
        let owner = crate::test_support::insert_user(&mut conn, "ws-owner");
        let viewer = crate::test_support::insert_user(&mut conn, "ws-viewer");
        let third = crate::test_support::insert_user(&mut conn, "ws-unrelated");
        let session = crate::test_support::insert_session(&mut conn, owner.id, "owner session");
        let other_session =
            crate::test_support::insert_session(&mut conn, third.id, "unrelated session");
        use crate::schema::secrets_generation as generation;
        let organization = generation::table
            .find(1i16)
            .select(generation::organization_id)
            .first::<Uuid>(&mut conn)
            .unwrap();
        diesel::update(generation::table.find(1i16))
            .set(generation::generation.eq(1i64))
            .execute(&mut conn)
            .unwrap();
        let runtime = RedactionRuntime::new();
        runtime
            .install(
                organization,
                1,
                vec![
                    (Uuid::new_v4(), SecretValue("a".into()), Some(owner.id)),
                    (
                        Uuid::new_v4(),
                        SecretValue("VIEWER_77".into()),
                        Some(viewer.id),
                    ),
                    (
                        Uuid::new_v4(),
                        SecretValue("THIRD_99".into()),
                        Some(third.id),
                    ),
                ],
            )
            .unwrap();
        drop(conn);
        let frame = || ServerToClient::AgentOutput {
            content: serde_json::json!({"type":"assistant","uuid":"a-provider-id","session_id":other_session.id,"message":{"role":"assistant","content":[{"type":"text","text":"a VIEWER_77 THIRD_99"}]}}),
            agent_type: shared::AgentType::Claude,
            meta: Some(shared::PortalMeta {
                created_at: Some("2026-11-10T01:02:03.000004".into()),
                ..Default::default()
            }),
        };
        let ServerToClient::AgentOutput { content, meta, .. } =
            sanitize_outbound(&db.pool, viewer.id, Some(session.id), frame()).unwrap()
        else {
            panic!("typed transport changed");
        };
        assert_eq!(content["type"], "assistant");
        assert_eq!(content["uuid"], "a-provider-id");
        assert_eq!(content["session_id"], other_session.id.to_string());
        assert_eq!(content["message"]["role"], "assistant");
        let text = content["message"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with(MASK));
        assert!(!text.contains("VIEWER_77"));
        assert!(text.contains("THIRD_99"));
        assert_eq!(
            meta.unwrap().created_at.as_deref(),
            Some("2026-11-10T01:02:03.000004")
        );
        let ServerToClient::AgentOutput { content, .. } =
            sanitize_outbound(&db.pool, viewer.id, None, frame()).unwrap()
        else {
            panic!("typed transport changed");
        };
        let text = content["message"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("a "));
        assert!(text.contains("THIRD_99"));
        let update = ServerToClient::SessionUpdate {
            session_id: session.id,
            git_branch: Some("a VIEWER_77 THIRD_99".into()),
            pr_url: None,
            repo_url: None,
            open_prs: vec![],
        };
        let ServerToClient::SessionUpdate {
            session_id,
            git_branch,
            ..
        } = sanitize_outbound(&db.pool, viewer.id, Some(other_session.id), update).unwrap()
        else {
            panic!("typed transport changed");
        };
        assert_eq!(session_id, session.id);
        let branch = git_branch.unwrap();
        assert!(branch.starts_with(MASK));
        assert!(!branch.contains("VIEWER_77"));
        assert!(branch.contains("THIRD_99"));
    }
}
