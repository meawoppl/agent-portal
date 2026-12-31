use super::continuations::handle_session_limit_reached;
use super::message_handlers::{
    handle_agent_output, replay_forward_opens_from_db, replay_pending_inputs_from_db,
    AgentOutputContext, AgentOutputFrame,
};
use super::permissions::{
    handle_permission_cancelled, handle_permission_request, PermissionRequestPayload,
};
use super::registration::{
    register_or_update_session, register_or_update_with_conn, RegistrationParams,
    RegistrationResult,
};
use super::turn_metrics::handle_turn_metrics_report;
use super::{ProxySender, SessionId, SessionManager};
use crate::AppState;
use axum::extract::ws::WebSocket;
use diesel::prelude::*;
use shared::{ProxyToServer, ServerToClient, ServerToProxy, SessionEndpoint};
use std::ops::ControlFlow;
use std::sync::Arc;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::db::session_lifecycle::lock_proxy_lifecycle;

fn mark_proxy_disconnected(
    conn: &mut diesel::PgConnection,
    session_id: Uuid,
) -> QueryResult<Option<String>> {
    crate::db::session_lifecycle::disconnect_if_active(conn, session_id)
}

/// Hold the shared-host lifecycle lock from final authorization through publication.
/// A committed stop either makes this token invalid or observes the published socket.
fn register_worker_socket(
    state: &AppState,
    params: &RegistrationParams<'_>,
    tx: &ProxySender,
    cancel: &tokio_util::sync::CancellationToken,
) -> (RegistrationResult, Option<u64>) {
    use crate::errors::AppError;
    use crate::schema::shared_host_sessions as workers;

    let id = params.claude_session_id;
    let mut published = None;
    let result = (|| {
        let mut conn = state.conn()?;
        // Unauthenticated requests do not acquire another computer's lifecycle lock.
        let bearer = params.auth_token.ok_or(AppError::Unauthorized)?;
        crate::handlers::proxy_tokens::verify_worker(&mut conn, bearer, id)?;
        conn.transaction::<_, AppError, _>(|conn| {
            if !crate::handlers::shared_dispatch::lock_host_for_session(conn, id)? {
                return Err(AppError::Unauthorized);
            }
            workers::table
                .find(id)
                .select(workers::session_id)
                .for_update()
                .first::<Uuid>(conn)
                .optional()?
                .ok_or(AppError::Unauthorized)?;
            let result = register_or_update_with_conn(state, conn, params);
            if result.success {
                published = Some(state.session_manager.register_session(
                    id.into(),
                    tx.clone(),
                    cancel.clone(),
                ));
            }
            Ok(result)
        })
    })();
    match result {
        Ok(result) => (result, published),
        Err(err) => {
            if let Some(generation) = published {
                state
                    .session_manager
                    .unregister_session(&id, Some(generation));
                cancel.cancel();
            }
            let retryable = !matches!(err, AppError::Unauthorized);
            (
                RegistrationResult {
                    success: false,
                    session_id: None,
                    owner_id: None,
                    error: Some(
                        if retryable {
                            "Worker registration temporarily unavailable"
                        } else {
                            "Authentication failed - please re-authenticate"
                        }
                        .into(),
                    ),
                    retryable,
                },
                None,
            )
        }
    }
}

#[tracing::instrument(
    skip_all,
    fields(user_id, session_name, session_id, computer, owner_id)
)]
pub async fn handle_session_socket(socket: WebSocket, app_state: Arc<AppState>) {
    use crate::operational_metrics::{SocketKind, SocketLifetime};
    let mut lifetime = SocketLifetime::new(SocketKind::Session);
    let session_manager = app_state.session_manager.clone();
    let db_pool = app_state.db_pool.clone();
    let conn = ws_bridge::server::into_connection::<SessionEndpoint>(socket);
    let (ws_sender, mut ws_receiver) = conn.split();
    let mut ws_sender = super::DeadlineSender(ws_sender);
    let (tx, mut rx) =
        super::session_manager::conn_channel::<ServerToProxy>(super::PROXY_CHANNEL_CAPACITY);

    lifetime.cancellation_reason = Some(tx.close_reason());
    let mut session_key: Option<SessionId> = None;
    let mut db_session_id: Option<Uuid> = None;
    let mut owner_id = None;
    let mut connection_gen: Option<u64> = None;

    // Server-side kill switch for this connection. Registered with the
    // SessionManager; fired when the manager evicts this connection (e.g.
    // its channel died while the socket lingered half-open, #1256) so the
    // recv loop below exits and normal cleanup runs.
    let cancel = rx.cancellation_token();

    let writer_cancel = cancel.clone();
    let writer_reason = tx.close_reason();
    let writer_pool = db_pool.clone();
    let send_task = tokio::spawn(async move {
        let mut bound_session = None;
        while let Some(mut msg) = rx.recv().await {
            if let ServerToProxy::RegisterAck {
                success: true,
                session_id,
                ..
            } = &msg
            {
                bound_session = Some(*session_id);
            }
            if let ServerToProxy::SequencedInput { session_id, .. } = &msg {
                bound_session = Some(*session_id);
            }
            if matches!(
                msg,
                ServerToProxy::AgentInput { .. } | ServerToProxy::SequencedInput { .. }
            ) {
                let pool = writer_pool.clone();
                let sanitized = writer_pool
                    .run_db_work(move || -> Result<_, crate::errors::AppError> {
                        if let ServerToProxy::AgentInput { content, .. }
                        | ServerToProxy::SequencedInput { content, .. } = &mut msg
                        {
                            use diesel::prelude::*;
                            let mut conn = pool.try_get().ok_or(
                                crate::errors::AppError::ServiceUnavailable(
                                    "Input redaction is busy; reconnect shortly",
                                ),
                            )?;
                            let rules = if let Some(session) = bound_session {
                                let owner = crate::schema::sessions::table
                                    .find(session)
                                    .select(crate::schema::sessions::user_id)
                                    .first::<Uuid>(&mut conn)?;
                                crate::secrets::redaction::snapshot_for_user(&mut conn, owner)?
                            } else {
                                let rules = crate::secrets::redaction::snapshot(&mut conn)?;
                                if !rules.is_empty() {
                                    return Err(crate::errors::AppError::ServiceUnavailable(
                                        "Input awaits verified session redaction",
                                    ));
                                }
                                rules
                            };
                            rules.redact_agent_json(content);
                        }
                        Ok(msg)
                    })
                    .await;
                match sanitized {
                    Ok(Ok(safe)) if !writer_cancel.is_cancelled() => msg = safe,
                    Ok(Ok(_)) => break,
                    _ => {
                        let _ = writer_reason.set("redaction_unavailable");
                        warn!(
                            "{}: proxy input held until current rules are available",
                            crate::markers::SECRET_REDACTION_FAILED
                        );
                        break;
                    }
                }
            }
            if ws_sender.send(msg).await.is_err() {
                let _ = writer_reason.set("write_failed");
                break;
            }
        }
        writer_cancel.cancel();
    });

    loop {
        let result = tokio::select! {
            result = ws_receiver.recv() => match result {
                Some(result) => result,
                None => break,
            },
            _ = cancel.cancelled() => {
                lifetime.reason = "server_closed";
                break;
            }
        };
        match result {
            Ok(proxy_msg) => {
                // Liveness stamp: any decodable inbound frame proves the
                // transport is alive (see liveness.rs).
                if let Some(key) = session_key.as_ref() {
                    session_manager.touch_session(key);
                }
                // Tunnel frames and live status do not touch PostgreSQL.
                let needs_db = !matches!(
                    &proxy_msg,
                    ProxyToServer::Heartbeat
                        | ProxyToServer::Ephemeral { .. }
                        | ProxyToServer::ToolProgress { .. }
                        | ProxyToServer::SessionStatus { .. }
                        | ProxyToServer::FileDownloadResponse(_)
                        | ProxyToServer::FileUploadResult(_)
                        | ProxyToServer::ForwardStatus(_)
                        | ProxyToServer::TunnelOpened(_)
                        | ProxyToServer::TunnelRefused(_)
                        | ProxyToServer::TunnelData(_)
                        | ProxyToServer::TunnelWindow(_)
                        | ProxyToServer::TunnelClose(_)
                );
                let state = app_state.clone();
                let sender = tx.clone();
                let cancellation = cancel.clone();
                let work = move || {
                    let ctx = ProxyCtx {
                        app_state: &state,
                        session_manager: &state.session_manager,
                        db_pool: &state.db_pool,
                        tx: &sender,
                        cancel: &cancellation,
                    };
                    let (mut key, mut id, mut generation, mut owner) =
                        (session_key, db_session_id, connection_gen, owner_id);
                    let flow = handle_proxy_message(
                        proxy_msg,
                        ctx,
                        &mut key,
                        &mut id,
                        &mut generation,
                        &mut owner,
                    );
                    (flow, key, id, generation, owner)
                };
                let result = if needs_db {
                    db_pool.run_db_work(work).await
                } else {
                    Ok(work())
                };
                let Ok((flow, key, id, generation, owner)) = result else {
                    lifetime.reason = "database_worker_failed";
                    break;
                };
                (session_key, db_session_id, connection_gen, owner_id) =
                    (key, id, generation, owner);
                lifetime.session_id = db_session_id;
                if flow.is_break() {
                    lifetime.reason = "registration_rejected";
                    // Registration failed (auth bypass / wrong token / no
                    // token) — RegisterAck { success: false } has already
                    // been queued; break so the WS closes cleanly without
                    // accepting any further messages on this connection.
                    break;
                }
            }
            Err(e) => {
                lifetime.receive_error(&e);
                tracing::debug!("Session websocket receive error: {}", e);
                continue;
            }
        }
    }

    // Close any port-forward tunnel streams opened on THIS connection before
    // awaiting send_task below: their relay tasks each hold a clone of `tx`,
    // so a stalled relay would otherwise keep the channel open and hang the
    // await (docs/PORT_FORWARDING.md). Bound to this connection's gen so a
    // concurrent reconnect's streams are untouched. Done regardless of
    // staleness — these streams rode this connection's now-dead sender.
    if let (Some(key), Some(gen)) = (session_key.as_ref(), connection_gen) {
        session_manager.close_tunnels_for_connection(key, gen);
        // The data plane exists only to serve THIS control connection, so it
        // goes with it — otherwise a later `open_tunnel` could route bytes into
        // a socket whose session is gone. Also gen-guarded, so a stale
        // teardown can't close a reconnect's data plane. The reverse is not
        // true: a data socket dropping on its own never touches the session,
        // it just reverts tunneling to this control socket.
        session_manager.close_data_plane_for_connection(key, gen);
    }

    let cleanup_pool = db_pool.clone();
    let cleanup = cleanup_pool
        .run_db_work(move || {
            let _lifecycle = session_key.as_deref().map(lock_proxy_lifecycle);
            let is_stale = session_key
                .as_ref()
                .zip(connection_gen)
                .is_some_and(|(key, gen)| !session_manager.is_current_connection(key, gen));
            if !is_stale {
                if let Some(session_id) = db_session_id {
                    match db_pool.get() {
                        Ok(mut conn) => match mark_proxy_disconnected(&mut conn, session_id) {
                            Ok(Some(session_name)) => {
                                super::member_status::notify_members_not_running(
                                    &session_manager,
                                    &mut conn,
                                    session_id,
                                    None,
                                );
                                app_state.notifications.emit(
                                    crate::push::NotificationEvent::SessionDisconnected {
                                        session_id,
                                        session_name,
                                    },
                                );
                            }
                            Ok(None) => {}
                            Err(e) => error!(
                                "Failed to persist proxy disconnect for session {session_id}: {e}"
                            ),
                        },
                        Err(e) => {
                            error!(
                            "Failed to get database connection for session disconnect cleanup: {}",
                            e
                        );
                        }
                    }

                    // With the proxy gone there is no tunnel path, so any cached
                    // port-health verdict is meaningless — drop it and nudge chips
                    // back to neutral. The reconnect's replayed `ForwardOpen` probe
                    // re-seeds a fresh verdict (None → Some broadcasts again).
                    if session_manager
                        .forwards
                        .forget_forward_health_for_session(session_id)
                        > 0
                    {
                        if let Some(key) = session_key.as_ref() {
                            session_manager.broadcast_to_web_clients(
                                key,
                                ServerToClient::ForwardsChanged {
                                    session_id,
                                    open_preview: false,
                                },
                            );
                        }
                    }
                }

                if let Some(key) = session_key {
                    session_manager.unregister_session(&key, connection_gen);
                }
            }
        })
        .await;
    if let Err(error) = cleanup {
        error!("Proxy disconnect worker failed: {error:?}");
    }

    // Drop our owned channel handle first so the send_task naturally
    // drains any queued messages (e.g. the auth-failure RegisterAck) and
    // exits when the channel closes, rather than being torn down before
    // the proxy sees the response.
    drop(tx);
    let mut send_task = send_task;
    if tokio::time::timeout(std::time::Duration::from_secs(15), &mut send_task)
        .await
        .is_err()
    {
        send_task.abort();
    }
}

/// Shared per-connection context for the proxy message handlers below.
/// Bundled so the handler signatures stay under the argument-count lint;
/// `Copy` so dispatch can pass it down freely. Mirrors `WebClientCtx` on the
/// web-client side. The three `&mut` connection states stay as separate
/// params — they are per-message mutable borrows, not shared context.
#[derive(Clone, Copy)]
struct ProxyCtx<'a> {
    app_state: &'a AppState,
    session_manager: &'a SessionManager,
    db_pool: &'a crate::db::DbPool,
    tx: &'a ProxySender,
    cancel: &'a tokio_util::sync::CancellationToken,
}

fn handle_proxy_message(
    proxy_msg: ProxyToServer,
    ctx: ProxyCtx<'_>,
    session_key: &mut Option<SessionId>,
    db_session_id: &mut Option<Uuid>,
    connection_gen: &mut Option<u64>,
    owner_id: &mut Option<Uuid>,
) -> ControlFlow<()> {
    let ProxyCtx {
        app_state,
        session_manager,
        db_pool,
        tx,
        cancel,
    } = ctx;
    if cancel.is_cancelled() {
        return ControlFlow::Break(());
    }
    match proxy_msg {
        ProxyToServer::Register(shared::RegisterFields {
            protocol_version,
            session_id: claude_session_id,
            session_name,
            auth_token,
            working_directory,
            resuming,
            git_branch,
            replay_after: _,
            client_version,
            replaces_session_id,
            hostname,
            launcher_id,
            agent_type,
            repo_url,
            scheduled_task_id,
            claude_args,
            capabilities,
        }) => {
            if let Err(error) = shared::protocol::check_protocol_version(protocol_version, "proxy")
            {
                let _ = tx.send(ServerToProxy::RegisterAck {
                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                    success: false,
                    session_id: claude_session_id,
                    error: Some(error),
                    max_image_mb: app_state.max_image_mb,
                    retryable: false,
                    tunnel_data_ticket: None,
                    tunnel_sizing: None,
                });
                return ControlFlow::Break(());
            }
            let key = SessionId::from(claude_session_id);

            // SECURITY (#780): authenticate *before* registering the socket
            // with the SessionManager. Previously the socket was registered
            // first, which meant any client that connected with a known or
            // guessed session UUID could be wired up to receive that
            // session's input messages *before* the DB rejected them — and
            // even if the DB rejected the registration, the unregister-on-
            // drop path could clobber a legitimate proxy that happened to
            // hold the same session UUID. Registering only after auth
            // closes both windows.
            let params = RegistrationParams {
                claude_session_id,
                session_name: &session_name,
                auth_token: auth_token.as_deref(),
                working_directory: &working_directory,
                resuming,
                git_branch: &git_branch,
                client_version: &client_version,
                replaces_session_id,
                hostname: hostname.as_deref().unwrap_or("unknown"),
                launcher_id,
                agent_type,
                repo_url: &repo_url,
                scheduled_task_id,
                claude_args: &claude_args,
            };
            let lifecycle = lock_proxy_lifecycle(&key);
            let worker = auth_token.as_deref().is_some_and(|token| {
                token.starts_with(crate::handlers::proxy_tokens::WORKER_PREFIX)
            });
            let (result, worker_socket) = if worker {
                register_worker_socket(app_state, &params, tx, cancel)
            } else {
                (register_or_update_session(app_state, &params), None)
            };

            // Data-plane ticket, minted only for proxies that advertise the
            // capability. Bound to this connection's generation (known only
            // after `register_session` below), so it cannot be replayed onto a
            // later reconnect. `None` ⇒ tunnel bytes keep riding this socket.
            // The negotiated sizing rides with it: reported in the ack so the
            // proxy configures its tunnel, and embedded in the ticket so the
            // data-socket registration knows it too (#1511).
            let mut tunnel_data_ticket = None;
            let mut tunnel_sizing = None;

            crate::operational_metrics::proxy_registration(result.success, resuming);
            if result.success {
                if let (Some(id), Ok(mut conn)) = (result.session_id, db_pool.get()) {
                    crate::log_context::record_session(&mut conn, id);
                }
                // Shared workers were published under the host lock. Publish
                // personal sockets after their existing database authorization.
                let gen = worker_socket.unwrap_or_else(|| {
                    session_manager.register_session(key, tx.clone(), cancel.clone())
                });
                drop(lifecycle);
                if let Some(id) = result.session_id {
                    super::permissions::retire_superseded_permissions(
                        session_manager,
                        &key,
                        id,
                        gen,
                        db_pool,
                    );
                }
                if capabilities
                    .iter()
                    .any(|c| c == shared::PROXY_CAPABILITY_TUNNEL_BINARY_V1)
                {
                    let sizing = shared::TunnelSizing::negotiate(&capabilities);
                    tunnel_data_ticket = crate::handlers::websocket::mint_tunnel_ticket(
                        &app_state.jwt_secret,
                        claude_session_id,
                        &key,
                        gen,
                        sizing,
                    );
                    // Only report sizing alongside a ticket the proxy can act on.
                    tunnel_sizing = tunnel_data_ticket.as_ref().map(|_| sizing);
                }
                *session_key = Some(key);
                *connection_gen = Some(gen);
                *db_session_id = result.session_id;
                *owner_id = result.owner_id;
            }

            let _ = tx.send(ServerToProxy::RegisterAck {
                protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                success: result.success,
                session_id: claude_session_id,
                error: result.error,
                // Deprecated wire field: no current proxy consumes it, but old
                // proxies deserialize `RegisterAck` without a serde default here
                // and would wedge on a missing field, so we keep sending it.
                max_image_mb: app_state.max_image_mb,
                retryable: result.retryable,
                tunnel_data_ticket,
                tunnel_sizing,
            });

            info!(
                "Session registered: {} ({}) - success: {}, client_version: {}",
                crate::log_context::label(&session_name),
                claude_session_id,
                result.success,
                client_version.as_deref().unwrap_or("unknown")
            );

            if result.success {
                if let Some(session_id) = *db_session_id {
                    replay_pending_inputs_from_db(db_pool, session_manager, session_id, tx);
                    replay_forward_opens_from_db(db_pool, session_id, tx);
                    // An idle session can reconnect without producing another turn-end event.
                    if let Err(err) =
                        crate::handlers::edit_stack::try_send_next_pending_edit_stack_item(
                            db_pool,
                            session_manager,
                            session_id,
                        )
                    {
                        warn!("Could not dispatch queued work on registration for {session_id}: {err:?}");
                    }
                }
            } else {
                // Auth bypass / wrong token / no token → tell the caller
                // to close the WebSocket after the RegisterAck flushes.
                return ControlFlow::Break(());
            }
        }
        ProxyToServer::AgentOutput {
            content,
            agent_type,
        } => {
            handle_agent_output(
                AgentOutputContext {
                    session_manager,
                    session_key,
                    db_session_id: *db_session_id,
                    owner_id: *owner_id,
                    db_pool,
                    notifications: &app_state.notifications,
                    tx,
                    image_store: &app_state.image_store,
                },
                AgentOutputFrame {
                    content,
                    seq: None,
                    agent_type,
                },
            );
        }
        ProxyToServer::SequencedOutput {
            seq,
            content,
            agent_type,
        } => {
            handle_agent_output(
                AgentOutputContext {
                    session_manager,
                    session_key,
                    db_session_id: *db_session_id,
                    owner_id: *owner_id,
                    db_pool,
                    notifications: &app_state.notifications,
                    tx,
                    image_store: &app_state.image_store,
                },
                AgentOutputFrame {
                    content,
                    seq: Some(seq),
                    agent_type,
                },
            );
        }
        ProxyToServer::Heartbeat => {
            let _ = tx.send(ServerToProxy::Heartbeat);
        }
        ProxyToServer::PermissionRequest {
            request_id,
            tool_name,
            input,
            permission_suggestions,
        } => {
            if let (Some(key), Some(session), Some(socket)) =
                (session_key.as_ref(), *db_session_id, *connection_gen)
            {
                handle_permission_request(
                    session_manager,
                    key,
                    session,
                    socket,
                    db_pool,
                    &app_state.notifications,
                    PermissionRequestPayload {
                        request_id,
                        tool_name,
                        input,
                        permission_suggestions,
                    },
                );
            }
        }
        ProxyToServer::PermissionCancelled { request_id } => {
            if let (Some(key), Some(session), Some(socket)) =
                (session_key.as_ref(), *db_session_id, *connection_gen)
            {
                handle_permission_cancelled(
                    session_manager,
                    key,
                    session,
                    socket,
                    db_pool,
                    request_id,
                );
            }
        }
        ProxyToServer::SessionUpdate {
            session_id: update_session_id,
            git_branch,
            pr_url,
            repo_url,
            open_prs,
        } => {
            handle_session_update(
                session_manager,
                session_key,
                *db_session_id,
                db_pool,
                SessionUpdatePayload {
                    update_session_id,
                    git_branch,
                    pr_url,
                    repo_url,
                    open_prs,
                },
            );
        }
        ProxyToServer::InputAck {
            session_id: ack_session_id,
            ack_seq,
            rejected_seq,
        } => {
            handle_input_ack(
                *db_session_id,
                db_pool,
                ack_session_id,
                ack_seq,
                rejected_seq,
            );
            if *db_session_id == Some(ack_session_id) && rejected_seq.is_none() {
                session_manager.try_end_scheduled_run(ack_session_id, db_pool);
            }
        }
        ProxyToServer::InputProgressAck {
            session_id: ack_session_id,
            client_msg_id,
            stage,
            message,
        } => {
            let Some(current_session_id) = *db_session_id else {
                return ControlFlow::Continue(());
            };
            if ack_session_id != current_session_id {
                warn!(
                    "InputProgressAck session_id mismatch: {} != {}",
                    ack_session_id, current_session_id,
                );
                return ControlFlow::Continue(());
            }
            // Record terminal stages for the idempotency gate (#1236): a
            // client resending this id after a reconnect gets the terminal
            // stage re-emitted instead of a duplicate delivery.
            match stage {
                shared::InputDeliveryStage::AgentAccepted => {
                    session_manager.record_input_terminal(
                        current_session_id,
                        client_msg_id,
                        super::session_manager::InputDeliveryState::Accepted,
                    );
                }
                shared::InputDeliveryStage::Failed => {
                    session_manager.record_input_terminal(
                        current_session_id,
                        client_msg_id,
                        super::session_manager::InputDeliveryState::Failed,
                    );
                }
                _ => {}
            }
            // Relay the proxy's per-stage delivery signal to the session's web
            // clients (#939); each frontend advances the matching optimistic
            // row by client_msg_id. A failure carries its reason, bounded,
            // since it comes from the peer.
            if let Some(key) = session_key {
                let message = (stage == shared::InputDeliveryStage::Failed)
                    .then(|| message.as_deref().and_then(failure_reason))
                    .flatten();
                session_manager.broadcast_to_web_clients(
                    key,
                    shared::ServerToClient::InputProgress {
                        client_msg_id,
                        stage,
                        message,
                        queued: false,
                    },
                );
            }
        }
        ProxyToServer::TurnMetricsReport(metrics) => {
            handle_turn_metrics_report(
                session_manager,
                session_key,
                *db_session_id,
                db_pool,
                *metrics,
            );
        }
        ProxyToServer::ToolProgress {
            session_id: _,
            tool_use_id,
            parent_tool_use_id,
            tool_name,
            elapsed_time_seconds,
            subagent_type,
            subagent_retry,
        } => {
            // Ephemeral live-status heartbeat: fan out to the session's web
            // clients only — deliberately NO DB write (unlike SequencedOutput).
            // A 20-minute tool call emits ~40 of these; persisting them would
            // bloat retention. If no client is connected it simply evaporates.
            if let Some(key) = session_key {
                session_manager.broadcast_to_web_clients(
                    key,
                    shared::ServerToClient::ToolProgress {
                        tool_use_id,
                        parent_tool_use_id,
                        tool_name,
                        elapsed_time_seconds,
                        subagent_type,
                        subagent_retry,
                    },
                );
            }
        }
        ProxyToServer::Ephemeral {
            session_id: _,
            payload,
        } => {
            // Neutral ephemeral live-status (muse deltas / task status): fan out
            // to web clients only — NO DB write, same contract as ToolProgress.
            // Evaporates if no client is connected.
            if let Some(key) = session_key {
                session_manager
                    .broadcast_to_web_clients(key, shared::ServerToClient::Ephemeral { payload });
            }
        }
        ProxyToServer::SessionLimitReached(fields) => {
            handle_session_limit_reached(
                app_state,
                session_manager,
                session_key,
                *db_session_id,
                db_pool,
                fields,
            );
        }
        ProxyToServer::FileDownloadResponse(response) => {
            let request_id = response.request_id;
            if !session_manager.complete_file_download(request_id, response) {
                warn!(
                    "Received FileDownloadResponse for unknown request {}",
                    request_id
                );
            }
        }
        ProxyToServer::FileUploadResult(result) => {
            // Relay the upload's terminal outcome to the session's web
            // clients — the uploader is holding back the prompt that
            // references the file until this arrives (#939 phase 4).
            if let Some(key) = session_key {
                session_manager.complete_attachment(key.as_uuid(), &result);
                session_manager.broadcast_to_web_clients(
                    key,
                    shared::ServerToClient::FileUploadResult(result),
                );
            }
        }
        ProxyToServer::SessionStatus { .. } => {}
        ProxyToServer::ForwardStatus(status) => {
            if let Some(session_id) = *db_session_id {
                // Record port health first (drives the chip's green/red tint
                // + app-name tooltip) and nudge web clients on change.
                let changed = session_manager.forwards.update_forward_health(
                    session_id,
                    status.port,
                    status.listening,
                    status.process.clone(),
                );
                if changed {
                    if let Some(key) = session_key.as_ref() {
                        session_manager.broadcast_to_web_clients(
                            key,
                            ServerToClient::ForwardsChanged {
                                session_id,
                                open_preview: false,
                            },
                        );
                    }
                }
                // `false` = nothing waiting: the unsolicited reply to a
                // reconnect-replayed `ForwardOpen`. Expected, not an error.
                session_manager
                    .forwards
                    .complete_forward_status(session_id, status);
            }
        }
        ProxyToServer::TunnelOpened(f) => {
            session_manager.tunnel_in(f.stream_id, super::TunnelIn::Opened);
        }
        ProxyToServer::TunnelRefused(f) => {
            session_manager.tunnel_in(f.stream_id, super::TunnelIn::Refused(f.reason));
        }
        ProxyToServer::TunnelData(f) => {
            session_manager.tunnel_data_in(&f);
        }
        ProxyToServer::TunnelWindow(f) => {
            session_manager.tunnel_in(f.stream_id, super::TunnelIn::Window(f.add_bytes));
        }
        ProxyToServer::TunnelClose(f) => {
            session_manager.tunnel_in(f.stream_id, super::TunnelIn::Close);
        }
    }
    ControlFlow::Continue(())
}

/// Payload of a `ProxyToServer::SessionUpdate` frame, bundled so
/// `handle_session_update` stays under the argument-count lint.
struct SessionUpdatePayload {
    update_session_id: Uuid,
    git_branch: Option<String>,
    pr_url: Option<String>,
    repo_url: Option<String>,
    open_prs: Vec<shared::PrRef>,
}

fn handle_session_update(
    session_manager: &SessionManager,
    session_key: &Option<SessionId>,
    db_session_id: Option<Uuid>,
    db_pool: &crate::db::DbPool,
    payload: SessionUpdatePayload,
) {
    let SessionUpdatePayload {
        update_session_id,
        git_branch,
        pr_url,
        repo_url,
        open_prs,
    } = payload;
    let Some(current_session_id) = db_session_id else {
        return;
    };
    let mut conn = match db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            error!(
                "Failed to get database connection for session update: {}",
                e
            );
            return;
        }
    };

    if current_session_id != update_session_id {
        warn!(
            "SessionUpdate session_id mismatch: {} != {}",
            update_session_id, current_session_id
        );
        return;
    }

    use crate::schema::sessions;
    if let Err(e) = diesel::update(sessions::table.find(current_session_id))
        .set((
            sessions::git_branch.eq(&git_branch),
            sessions::pr_url.eq(&pr_url),
            sessions::repo_url.eq(&repo_url),
            sessions::open_prs.eq(crate::models::JsonVec(open_prs.clone())),
        ))
        .execute(&mut conn)
    {
        error!("Failed to update session metadata: {}", e);
    } else {
        info!(
            session_id = %current_session_id,
            branch = %crate::log_context::label(git_branch.as_deref().unwrap_or("none")),
            has_pr = pr_url.is_some(), has_repo = repo_url.is_some(), open_prs = open_prs.len(),
            "Session metadata updated"
        );

        if let Some(ref key) = session_key {
            session_manager.broadcast_to_web_clients(
                key,
                shared::ServerToClient::SessionUpdate {
                    session_id: current_session_id,
                    git_branch,
                    pr_url,
                    repo_url,
                    open_prs,
                },
            );
        }
    }
}

fn handle_input_ack(
    db_session_id: Option<Uuid>,
    db_pool: &crate::db::DbPool,
    ack_session_id: Uuid,
    ack_seq: i64,
    rejected_seq: Option<i64>,
) {
    let Some(current_session_id) = db_session_id else {
        return;
    };

    if ack_session_id != current_session_id {
        warn!(
            "InputAck session_id mismatch: {} != {}",
            ack_session_id, current_session_id
        );
        return;
    }

    if rejected_seq.is_some_and(|seq| seq <= 0 || ack_seq != 0) {
        warn!(
            "Ignoring invalid terminal input rejection for session {}",
            current_session_id
        );
        return;
    }
    let mut conn = match db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            if let Some(seq) = rejected_seq {
                error!(
                    "{}: session {} seq {}: {}",
                    crate::markers::INPUT_REJECTION_PERSIST_FAILED,
                    current_session_id,
                    seq,
                    e
                );
            } else {
                error!("Failed to get database connection for input ack: {}", e);
            }
            return;
        }
    };

    use crate::schema::pending_inputs;
    let rows = pending_inputs::table.filter(pending_inputs::session_id.eq(current_session_id));
    let deleted = if let Some(seq) = rejected_seq {
        diesel::delete(rows.filter(pending_inputs::seq_num.eq(seq))).execute(&mut conn)
    } else {
        diesel::delete(rows.filter(pending_inputs::seq_num.le(ack_seq))).execute(&mut conn)
    };

    match deleted {
        Ok(count) => {
            info!(
                "Deleted {} pending inputs for session {} (ack_seq={}, rejected_seq={:?})",
                count, current_session_id, ack_seq, rejected_seq
            );
        }
        Err(e) => {
            if let Some(seq) = rejected_seq {
                error!(
                    "{}: session {} seq {}: {}",
                    crate::markers::INPUT_REJECTION_PERSIST_FAILED,
                    current_session_id,
                    seq,
                    e
                );
            } else {
                error!("Failed to delete pending inputs: {}", e);
            }
        }
    }
}

/// Longest delivery-failure reason relayed to browsers, in characters.
const MAX_FAILURE_REASON_CHARS: usize = 200;

/// A peer's delivery-failure reason made safe to show: control characters
/// dropped, at most [`MAX_FAILURE_REASON_CHARS`] characters (never splitting
/// one), and nothing left means no reason.
fn failure_reason(raw: &str) -> Option<String> {
    let reason: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_FAILURE_REASON_CHARS)
        .collect();
    let reason = reason.trim();
    (!reason.is_empty()).then(|| reason.to_string())
}

#[cfg(test)]
mod failure_reason_tests {
    use super::*;

    #[test]
    fn rejected_input_ack_removes_only_the_bound_unsent_row_and_is_idempotent() {
        use crate::schema::{pending_inputs, users};
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "input_rejection");
        let session = crate::test_support::insert_session(&mut conn, user.id, "rejection");
        let other = crate::test_support::insert_session(&mut conn, user.id, "other");
        for session_id in [session.id, other.id] {
            for seq_num in [1, 2, 3] {
                diesel::insert_into(pending_inputs::table)
                    .values(crate::models::NewPendingInput {
                        session_id,
                        seq_num,
                        content: "queued".into(),
                        send_mode: "normal".into(),
                        client_msg_id: None,
                        reasoning_effort: None,
                    })
                    .execute(&mut conn)
                    .unwrap();
            }
        }
        let remaining = |conn: &mut diesel::PgConnection, id| {
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(id))
                .select(pending_inputs::seq_num)
                .order(pending_inputs::seq_num)
                .load::<i64>(conn)
                .unwrap()
        };
        handle_input_ack(Some(session.id), &pool, session.id, 0, Some(2));
        assert_eq!(remaining(&mut conn, session.id), [1, 3]);
        handle_input_ack(Some(session.id), &pool, session.id, 0, Some(2));
        assert_eq!(remaining(&mut conn, session.id), [1, 3]);
        handle_input_ack(Some(session.id), &pool, other.id, 0, Some(1));
        assert_eq!(remaining(&mut conn, other.id), [1, 2, 3]);
        handle_input_ack(Some(session.id), &pool, session.id, 3, Some(3));
        handle_input_ack(Some(session.id), &pool, session.id, 0, Some(0));
        assert_eq!(
            remaining(&mut conn, session.id),
            [1, 3],
            "malformed mixed/zero acknowledgements cannot remove rows"
        );
        handle_input_ack(Some(session.id), &pool, session.id, 1, None);
        assert_eq!(
            remaining(&mut conn, session.id),
            [3],
            "legacy cumulative acceptance remains supported"
        );
        diesel::delete(users::table.find(user.id))
            .execute(&mut conn)
            .unwrap();
    }

    #[test]
    fn reasons_are_bounded_cleaned_and_empty_is_none() {
        assert_eq!(
            failure_reason("The agent rejected this input").as_deref(),
            Some("The agent rejected this input")
        );
        assert_eq!(failure_reason(" \n\t\u{7} "), None);
        assert_eq!(
            failure_reason("line\nbreak\u{1b}[31m").as_deref(),
            Some("linebreak[31m")
        );
        let long = "é".repeat(500);
        let bounded = failure_reason(&long).unwrap();
        assert_eq!(bounded.chars().count(), MAX_FAILURE_REASON_CHARS);
        assert!(bounded.chars().all(|c| c == 'é'));
    }
}

#[cfg(test)]
mod disconnect_status_tests {
    use super::*;
    use crate::schema::sessions;
    use shared::SessionStatus;

    #[test]
    fn replaced_session_cannot_be_resurrected_by_disconnect() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = crate::test_support::insert_user(conn, "proxy-disconnect");
            let session = crate::test_support::insert_session(conn, user.id, "proxy-disconnect");
            diesel::update(sessions::table.find(session.id))
                .set(sessions::status.eq(SessionStatus::Replaced.as_str()))
                .execute(conn)?;
            assert_eq!(mark_proxy_disconnected(conn, session.id)?, None);
            assert_eq!(
                sessions::table
                    .find(session.id)
                    .select(sessions::status)
                    .first::<String>(conn)?,
                SessionStatus::Replaced.as_str()
            );

            diesel::update(sessions::table.find(session.id))
                .set(sessions::status.eq(SessionStatus::Active.as_str()))
                .execute(conn)?;
            assert_eq!(
                mark_proxy_disconnected(conn, session.id)?.as_deref(),
                Some(session.session_name.as_str())
            );
            assert_eq!(mark_proxy_disconnected(conn, session.id)?, None);
            assert_eq!(
                sessions::table
                    .find(session.id)
                    .select(sessions::status)
                    .first::<String>(conn)?,
                SessionStatus::Disconnected.as_str()
            );
            Ok(())
        });
    }
}

#[cfg(test)]
mod shared_worker_registration_tests {
    use super::*;
    use crate::handlers::{proxy_tokens, shared_dispatch};
    use crate::schema::{sessions, shared_host_sessions as workers, shared_hosts as hosts, users};
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

    #[test]
    fn revoke_first_denies_publication_and_registration_first_exposes_exact_generation() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let state = test_app_state(pool.clone());
        let manager = &state.session_manager;
        let owner = insert_user(&mut conn, "worker-registration-fence");
        let host = diesel::insert_into(hosts::table)
            .values((
                hosts::owner_user_id.eq(owner.id),
                hosts::name.eq("worker fence"),
                hosts::max_sessions.eq(1),
            ))
            .returning(hosts::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap();

        for revoke_first in [true, false] {
            let session = insert_session(&mut conn, owner.id, "worker fence");
            let candidate = format!("{}{}", proxy_tokens::WORKER_PREFIX, Uuid::new_v4().simple());
            let issued = proxy_tokens::issue_shared_worker_token(
                &mut conn, owner.id, session.id, &candidate,
            )
            .unwrap();
            diesel::insert_into(workers::table)
                .values((
                    workers::host_id.eq(host),
                    workers::session_id.eq(session.id),
                    workers::phase.eq("running"),
                    workers::token_id.eq(issued.row_id),
                ))
                .execute(&mut conn)
                .unwrap();

            let (tx, mut rx) = super::super::session_manager::conn_channel(4);
            let cancel = rx.cancellation_token();
            let params = RegistrationParams {
                claude_session_id: session.id,
                session_name: "worker fence",
                auth_token: Some(&candidate),
                working_directory: "/workspace",
                resuming: true,
                git_branch: &None,
                client_version: &None,
                replaces_session_id: None,
                hostname: "worker",
                launcher_id: None,
                agent_type: shared::AgentType::Claude,
                repo_url: &None,
                scheduled_task_id: None,
                claude_args: &Vec::new(),
            };

            // A successful verification before a stop is insufficient for publication.
            assert_eq!(
                proxy_tokens::verify_worker(&mut conn, &candidate, session.id).unwrap(),
                owner.id
            );
            if revoke_first {
                assert!(shared_dispatch::pause_connected_shared_worker(
                    &mut conn, manager, session.id
                )
                .unwrap());
            }
            let (result, generation) = register_worker_socket(&state, &params, &tx, &cancel);
            if revoke_first {
                assert!(!result.success);
                assert!(generation.is_none());
                assert!(!manager.is_proxy_connected(&session.id));
            } else {
                assert!(result.success, "{:?}", result.error);
                let generation = generation.unwrap();
                assert_eq!(
                    manager.current_connection_gen(&session.id),
                    Some(generation)
                );
                assert!(shared_dispatch::pause_connected_shared_worker(
                    &mut conn, manager, session.id
                )
                .unwrap());
                assert!(matches!(
                    rx.try_recv().unwrap(),
                    ServerToProxy::SessionTerminated { .. }
                ));
                manager.unregister_session(&session.id, Some(generation));
            }
            diesel::update(workers::table.find(session.id))
                .set(workers::phase.eq("stopped"))
                .execute(&mut conn)
                .unwrap();
            diesel::delete(sessions::table.find(session.id))
                .execute(&mut conn)
                .unwrap();
        }
        diesel::delete(hosts::table.find(host))
            .execute(&mut conn)
            .unwrap();
        diesel::delete(users::table.find(owner.id))
            .execute(&mut conn)
            .unwrap();
    }
}
