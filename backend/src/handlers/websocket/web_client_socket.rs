mod claude_stream_redaction;
mod subscriptions;

use super::browser_redaction::{CheckFailed, CheckedRules};
use super::permissions::{handle_permission_response, replay_pending_permission};
use super::replay::replay_history;
use super::session_manager::{outbound::Delivery, DedupVerdict, EnqueueInput, InputDeliveryState};
use super::uploads::{handle_file_upload_chunk, handle_file_upload_start, PendingUpload};
use super::{SessionId, SessionManager, WebClientSender};
use crate::errors::AppError;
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

mod authorization;
use authorization::{authorize_linked_outbound, OutboundAuthorization, LINKED_RECHECK_INTERVAL};
use subscriptions::{SubscriptionEvent, Subscriptions};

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
                "{}: closing browser socket after its redaction database deadline",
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
    let mut multiplex = false;
    let mut subscriptions = Subscriptions::default();
    let mut session_list_updates = false;
    let mut working_group_updates = false;
    let mut attention_updates = false;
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

    // Streaming output shares a two-second authorization window per socket;
    // every incoming command still checks live authority. Forced idle checks
    // close revoked sockets even when no traffic is flowing.
    let mut outbound_auth = OutboundAuthorization::default();
    let mut stream_redaction = claude_stream_redaction::Stream::default();
    let mut recheck = tokio::time::interval(LINKED_RECHECK_INTERVAL);
    // A home socket can idle without subscriptions. Reopening a session
    // needs one current access check, even if many ticks elapsed while idle.
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    'socket: loop {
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
            _ = recheck.tick(), if linked.is_some() || !subscriptions.is_empty() => {
                if authorize_linked_outbound(linked.as_ref(), &app_state, &mut outbound_auth, true).await.is_err() { lifetime.reason = "auth"; break; }
                if !subscriptions.is_empty() {
                    for ended in subscriptions.sweep_revoked(&app_state, user_id).await {
                        if ws_sender.send(ended).await.is_err() { lifetime.reason = "write_failed"; break 'socket; }
                    }
                }
            }
            (subscription_id, event) = subscriptions.next(), if !subscriptions.is_empty() => {
                let outgoing = match event {
                    SubscriptionEvent::Ended(reason) => {
                        subscriptions::Outgoing::Control(subscriptions.end(subscription_id, reason))
                    }
                    event => subscriptions.prepare_delivery(subscription_id, event, &app_state, user_id).await,
                };
                match outgoing {
                    subscriptions::Outgoing::Session { session_id, json } => {
                        // Check after redaction and mailbox waits, immediately before delivery.
                        if subscriptions::check_delivery(&app_state, linked.as_ref(), session_id, user_id).await.is_err() {
                            if ws_sender.send(subscriptions.end(subscription_id, "Session access unavailable")).await.is_err() { break; }
                        } else if ws_sender.send_json(json).await.is_err() {
                            lifetime.reason = "write_failed";
                            break;
                        }
                    }
                    subscriptions::Outgoing::Control(frame) => {
                        if ws_sender.send(frame).await.is_err() { lifetime.reason = "write_failed"; break; }
                    }
                }
            }
            replayed = async {
                match pending_replay.as_mut() {
                    Some(replay) => replay.recv().await,
                    None => std::future::pending().await,
                }
            }, if pending_replay.is_some() => {
                match replayed {
                    Some(Ok(msg)) => {
                        if authorize_linked_outbound(linked.as_ref(), &app_state, &mut outbound_auth, false).await.is_err() { lifetime.reason = "auth"; break; }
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
                if matches!(frame, ServerToClient::SessionAttention { .. }) && !attention_updates {
                    continue;
                }
                if authorize_linked_outbound(linked.as_ref(), &app_state, &mut outbound_auth, false).await.is_err() { lifetime.reason = "auth"; break; }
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
                                if session_key.is_some() || !subscriptions.is_empty() { break; }
                                if let Some(auth) = &linked {
                                    if auth.authorize_off_thread(&app_state, shared::api::TokenScope::Read).await.is_err() {
                                        lifetime.reason = "auth";
                                        break;
                                    }
                                }
                                let rejected = error.is_some();
                                multiplex = !rejected && capabilities.iter().any(|cap| cap == shared::protocol::CLIENT_CAPABILITY_SESSION_SUBSCRIPTIONS);
                                session_list_updates = capabilities.iter().any(|cap| cap == shared::protocol::CLIENT_CAPABILITY_SESSION_LIST);
                                working_group_updates = capabilities.iter().any(|cap| cap == shared::protocol::CLIENT_CAPABILITY_WORKING_GROUPS);
                                attention_updates = capabilities.iter().any(|cap| cap == shared::protocol::CLIENT_CAPABILITY_SESSION_ATTENTION);
                                if ws_sender.send(ServerToClient::HelloAck {
                                    protocol_version: shared::protocol::PROTOCOL_VERSION,
                                    capabilities: if multiplex { vec![shared::protocol::CLIENT_CAPABILITY_SESSION_SUBSCRIPTIONS.into()] } else { Vec::new() },
                                    success: !rejected,
                                    error,
                                }).await.is_err() || rejected { break; }
                                if session_list_updates && tx.send(ServerToClient::SessionListChanged).is_err() {
                                    break;
                                }
                                // The watcher sends it, keeping this socket's
                                // snapshots in the order they were read.
                                if attention_updates {
                                    session_manager.request_attention_snapshot(user_id);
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
                        if multiplex {
                            if let Some(reply) = subscriptions.handle(
                                client_msg, &app_state, linked.as_ref(), user_id, browser_consent_until,
                            ).await {
                                if ws_sender.send(reply).await.is_err() { lifetime.reason = "write_failed"; break; }
                            }
                            continue;
                        }
                        if matches!(client_msg, ClientToServer::Subscribe { .. } | ClientToServer::Unsubscribe { .. } | ClientToServer::Session { .. }) {
                            if ws_sender.send(ServerToClient::Error { message: "Session subscriptions require negotiation".into() }).await.is_err() { break; }
                            continue;
                        }
                        let state = app_state.clone();
                        let sender = tx.clone();
                        let uploads = std::mem::take(&mut pending_uploads);
                        let replay = pending_replay.take();
                        let cancel = queue_cancel.clone();
                        let scope = crate::handlers::federation::message_scope(&client_msg);
                        let command = move || {
                            let ctx = WebClientCtx {
                                app_state: &state, session_manager: &state.session_manager,
                                db_pool: &state.db_pool, tx: &sender, user_id,
                                initial_replay_limit, browser_consent_until,
                            };
                            let (mut key, mut id, mut uploads, mut replay) =
                                (session_key, verified_session_id, uploads, replay);
                            let close = cancel.is_cancelled() || handle_web_client_message(client_msg, ctx, &mut key, &mut id, &mut uploads, &mut replay);
                            (close, key, id, uploads, replay)
                        };
                        let result = if let Some(auth) = &linked {
                            auth.run_authorized_command(&app_state, scope, command).await
                        } else {
                            db_pool.run_db_work(command).await
                        };
                        let Ok((close, key, id, uploads, replay)) = result else {
                            lifetime.reason = if linked.is_some() { "auth" } else { "database_worker_failed" };
                            break;
                        };
                        (session_key, verified_session_id, pending_uploads, pending_replay) = (key, id, uploads, replay);
                        if close { break; }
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
        ClientToServer::Subscribe { .. }
        | ClientToServer::Unsubscribe { .. }
        | ClientToServer::Session { .. } => false, // handled by subscriptions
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
            sha256: _,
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
            let key = SessionId::from(session_id);
            *session_key = Some(key);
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
mod outbound_authorization_tests;

#[cfg(test)]
mod viewer_rejection_tests;

#[cfg(test)]
mod queued_input_tests;

#[cfg(test)]
mod owner_redaction_tests;
