use axum::extract::ws::WebSocket;
use diesel::prelude::*;
#[cfg(test)]
use shared::ServerToClient;
use shared::{LauncherEndpoint, LauncherRejectReason, LauncherToServer, ServerToLauncher};
use std::sync::Arc;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::LauncherConnection;
use crate::{
    db::launch_receipts::{self, LauncherEpoch},
    handlers::proxy_tokens::{
        issue_proxy_token, verify_and_get_user_with_token, TokenPersist, VerifiedProxyToken,
    },
    schema::proxy_auth_tokens,
    AppState,
};

mod backoff;
mod messages;
mod reconcile;
mod token_refresh;

#[cfg(test)]
use backoff::{crashloop_give_up, exit_is_launch_failure, launch_backoff, LAUNCH_CRASHLOOP_GIVEUP};
use messages::handle_launcher_message;
#[cfg(test)]
pub(crate) use reconcile::load_desired_sessions;
#[cfg(test)]
use reconcile::reconcile_resume_flag;
#[cfg(test)]
use token_refresh::{launcher_token_needs_refresh, recent_refresh_cutoff, token_grace_expires_at};
use token_refresh::{maybe_issue_launcher_token_refresh, PendingTokenRefresh};

fn launcher_server_capabilities(managed_human_checkpoints: bool) -> Vec<String> {
    let mut capabilities = vec![
        shared::SERVER_CAPABILITY_SYSTEM_STATS.to_string(),
        shared::SERVER_CAPABILITY_CONTINUATION_RECEIPTS.into(),
        shared::SERVER_CAPABILITY_DURABLE_LAUNCH.into(),
        shared::SERVER_CAPABILITY_SCHEDULED_INPUT_RECEIPTS.into(),
    ];
    if managed_human_checkpoints {
        capabilities.push(shared::SERVER_CAPABILITY_HUMAN_CHECKPOINTS.into());
    }
    capabilities
}

#[cfg(test)]
#[test]
fn durable_receipts_do_not_depend_on_human_checkpoint_opt_in() {
    for enabled in [false, true] {
        let capabilities = launcher_server_capabilities(enabled);
        for receipt in [
            shared::SERVER_CAPABILITY_CONTINUATION_RECEIPTS,
            shared::SERVER_CAPABILITY_DURABLE_LAUNCH,
            shared::SERVER_CAPABILITY_SCHEDULED_INPUT_RECEIPTS,
        ] {
            assert!(capabilities.iter().any(|cap| cap == receipt));
        }
        assert_eq!(
            capabilities
                .iter()
                .any(|cap| cap == shared::SERVER_CAPABILITY_HUMAN_CHECKPOINTS),
            enabled,
        );
    }
}

/// Outcome of the synchronous half of launcher registration; the async half
/// sends the matching `LauncherRegisterAck`.
enum LauncherAuth {
    Verified(Uuid, Option<PendingTokenRefresh>),
    /// A session or launch token tried to register a launcher.
    SessionCredential,
    /// The DB failed while checking the token; retryable.
    Unavailable,
    /// Dev mode accepts any token as the dev user, if one exists.
    DevFallback(Option<Uuid>),
    Rejected,
    /// No pooled connection; retryable.
    DatabaseError,
}

#[tracing::instrument(skip_all, fields(user_id, computer, launcher, launcher_id))]
pub async fn handle_launcher_socket(socket: WebSocket, app_state: Arc<AppState>) {
    use crate::operational_metrics::{SocketKind, SocketLifetime};
    let mut lifetime = SocketLifetime::new(SocketKind::Launcher);
    let conn = ws_bridge::server::into_connection::<LauncherEndpoint>(socket);
    let (ws_sender, mut ws_receiver) = conn.split();
    let mut ws_sender = super::DeadlineSender(ws_sender);

    // Wait for LauncherRegister message
    let (
        launcher_id,
        launcher_name,
        hostname,
        user_id,
        working_directory,
        version,
        capabilities,
        pending_token_refresh,
        daemon_epoch,
    ) = loop {
        match ws_receiver.recv().await {
            Some(Ok(LauncherToServer::LauncherRegister {
                protocol_version,
                launcher_id,
                launcher_name,
                auth_token,
                hostname,
                working_directory,
                version,
                capabilities,
                daemon_epoch,
            })) => {
                if let Err(error) =
                    shared::protocol::check_protocol_version(protocol_version, "launcher")
                {
                    let _ = ws_sender
                        .send(ServerToLauncher::LauncherRegisterAck {
                            protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                            success: false,
                            launcher_id,
                            error: Some(error),
                            fatal: true,
                            capabilities: Vec::new(),
                            // Keep the rejection decodable by legacy launchers.
                            reject_reason: None,
                        })
                        .await;
                    return;
                }
                // Authenticate and, for live launcher credentials, opportunistically
                // rotate legacy non-expiring or half-lived tokens while the
                // websocket is healthy (#1237 part 2).
                let (user_id, pending_token_refresh) = if let Some(ref token) = auth_token {
                    let state = app_state.clone();
                    let token = token.clone();
                    let auth = app_state
                        .db_pool
                        .run_db_work(move || {
                            let Ok(mut conn) = state.db_pool.get() else {
                                return LauncherAuth::DatabaseError;
                            };
                            if token.starts_with(crate::handlers::proxy_tokens::WORKER_PREFIX) {
                                return LauncherAuth::SessionCredential;
                            }
                            match verify_and_get_user_with_token(&state, &mut conn, &token) {
                                Ok(verified)
                                    if verified.token.session_id.is_some()
                                        || verified.token.name
                                            == crate::handlers::proxy_tokens::LAUNCH_TOKEN_NAME =>
                                {
                                    LauncherAuth::SessionCredential
                                }
                                Ok(verified) => {
                                    info!(
                                        user_id = %verified.user_id,
                                        "Launcher authenticated"
                                    );
                                    let refresh = maybe_issue_launcher_token_refresh(
                                        &state, &mut conn, &verified,
                                    );
                                    LauncherAuth::Verified(verified.user_id, refresh)
                                }
                                Err(crate::errors::AppError::ServiceUnavailable(_)) => {
                                    LauncherAuth::Unavailable
                                }
                                Err(_) if state.dev_mode => LauncherAuth::DevFallback(
                                    crate::auth::dev_user(&mut conn).ok().map(|user| user.id),
                                ),
                                Err(_) => LauncherAuth::Rejected,
                            }
                        })
                        .await
                        .unwrap_or(LauncherAuth::DatabaseError);
                    match auth {
                        LauncherAuth::Verified(user_id, refresh) => (user_id, refresh),
                        LauncherAuth::DevFallback(Some(id)) => (id, None),
                        LauncherAuth::SessionCredential => {
                            lifetime.reason = "auth";
                            let _ = ws_sender
                                .send(ServerToLauncher::LauncherRegisterAck {
                                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                                    capabilities: Vec::new(),
                                    success: false,
                                    fatal: true,
                                    launcher_id,
                                    error: Some(
                                        "Session credentials cannot register launchers".into(),
                                    ),
                                    reject_reason: None,
                                })
                                .await;
                            return;
                        }
                        LauncherAuth::Unavailable => {
                            lifetime.reason = "registration_unavailable";
                            // Transient DB failure while checking the token: the
                            // token was never evaluated. Must not be fatal: a fatal
                            // AuthFailed parks the launcher for a deploy blip
                            // (#1264). Non-fatal -> normal reconnect backoff.
                            let _ = ws_sender
                                .send(ServerToLauncher::LauncherRegisterAck {
                                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                                    capabilities: Vec::new(),
                                    success: false,
                                    fatal: false,
                                    launcher_id,
                                    error: Some(
                                        "Server temporarily unavailable - retrying".to_string(),
                                    ),
                                    reject_reason: None,
                                })
                                .await;
                            return;
                        }
                        LauncherAuth::DevFallback(None) => {
                            lifetime.reason = "auth";
                            let _ = ws_sender
                                .send(ServerToLauncher::LauncherRegisterAck {
                                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                                    capabilities: Vec::new(),
                                    success: false,
                                    fatal: true,
                                    launcher_id,
                                    error: Some("Dev user missing".to_string()),
                                    reject_reason: Some(LauncherRejectReason::AuthFailed),
                                })
                                .await;
                            return;
                        }
                        LauncherAuth::Rejected => {
                            lifetime.reason = "auth";
                            let _ = ws_sender
                                .send(ServerToLauncher::LauncherRegisterAck {
                                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                                    capabilities: Vec::new(),
                                    success: false,
                                    fatal: true,
                                    launcher_id,
                                    error: Some("Authentication failed".to_string()),
                                    reject_reason: Some(LauncherRejectReason::AuthFailed),
                                })
                                .await;
                            return;
                        }
                        LauncherAuth::DatabaseError => {
                            lifetime.reason = "registration_unavailable";
                            let _ = ws_sender
                                .send(ServerToLauncher::LauncherRegisterAck {
                                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                                    capabilities: Vec::new(),
                                    success: false,
                                    fatal: false,
                                    launcher_id,
                                    error: Some("Database error".to_string()),
                                    reject_reason: None,
                                })
                                .await;
                            return;
                        }
                    }
                } else if app_state.dev_mode {
                    let state = app_state.clone();
                    match app_state
                        .db_pool
                        .run_db_work(move || get_dev_user_id(&state))
                        .await
                        .ok()
                        .flatten()
                    {
                        Some(id) => (id, None),
                        None => {
                            let _ = ws_sender
                                .send(ServerToLauncher::LauncherRegisterAck {
                                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                                    capabilities: Vec::new(),
                                    success: false,
                                    fatal: true,
                                    launcher_id,
                                    error: Some("Dev user missing".to_string()),
                                    reject_reason: Some(LauncherRejectReason::AuthFailed),
                                })
                                .await;
                            return;
                        }
                    }
                } else {
                    let _ = ws_sender
                        .send(ServerToLauncher::LauncherRegisterAck {
                            protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                            capabilities: Vec::new(),
                            success: false,
                            fatal: true,
                            launcher_id,
                            error: Some("No auth token provided".to_string()),
                            reject_reason: Some(LauncherRejectReason::AuthFailed),
                        })
                        .await;
                    return;
                };

                break (
                    launcher_id,
                    launcher_name,
                    hostname,
                    user_id,
                    working_directory,
                    version,
                    capabilities,
                    pending_token_refresh,
                    daemon_epoch,
                );
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => {
                lifetime.receive_error(&e);
                tracing::debug!("Launcher receive error during registration: {}", e);
                continue;
            }
            None => return,
        }
    };

    tracing::Span::current().record("computer", crate::log_context::label(&hostname));
    tracing::Span::current().record("launcher", crate::log_context::label(&launcher_name));
    tracing::Span::current().record("launcher_id", tracing::field::display(launcher_id));
    tracing::Span::current().record("user_id", tracing::field::display(user_id));
    // Reject if user already has too many launchers
    const MAX_LAUNCHERS_PER_USER: usize = 10;
    let user_launcher_count = app_state.session_manager.launcher_count_for_user(user_id);

    if user_launcher_count >= MAX_LAUNCHERS_PER_USER {
        error!(
            "User {} has {} launchers, rejecting new registration (max {})",
            user_id, user_launcher_count, MAX_LAUNCHERS_PER_USER
        );
        let _ = ws_sender
            .send(ServerToLauncher::LauncherRegisterAck {
                protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                capabilities: Vec::new(),
                success: false,
                launcher_id,
                fatal: true,
                error: Some(format!(
                    "You already have {} launchers connected (max {}). \
                     Disconnect an existing launcher before starting a new one.",
                    user_launcher_count, MAX_LAUNCHERS_PER_USER
                )),
                reject_reason: Some(LauncherRejectReason::TooManyLaunchers),
            })
            .await;
        return;
    }

    // Create channel for sending messages to this launcher
    let (tx, mut rx) =
        super::session_manager::conn_channel::<ServerToLauncher>(super::LAUNCHER_CHANNEL_CAPACITY);
    let tx_for_sync = tx.clone();

    // Server-side kill switch: fired by the SessionManager if it evicts this
    // connection (channel dead / half-open socket, #1256) so the select loop
    // below exits and the launcher's reconnect logic takes over.
    lifetime.cancellation_reason = Some(tx.close_reason());
    let cancel = rx.cancellation_token();

    // Atomically check for duplicate (user_id, hostname) and register. See
    // `SessionManager::try_register_launcher` — the check + claim happen under
    // a single DashMap shard lock to close the TOCTOU window that existed
    // between separate `find_duplicate_launcher` and `register_launcher`
    // calls (closes #790).
    let register_result = app_state.session_manager.try_register_launcher(
        launcher_id,
        LauncherConnection {
            log_span: tracing::Span::none(),
            system: None,
            sender: tx,
            launcher_name: launcher_name.clone(),
            hostname: hostname.clone(),
            user_id,
            running_sessions: Vec::new(),
            working_directory,
            version: version.unwrap_or_default(),
            capabilities,
            cancel: cancel.clone(),
            gen: 0, // stamped by try_register_launcher
            last_seen: std::sync::atomic::AtomicU64::new(0), // stamped by try_register_launcher
        },
    );

    let connection_gen = match register_result {
        Ok(gen) => gen,
        Err(existing_name) => {
            warn!(
                "Rejecting duplicate launcher '{}' from {} (user {}) — '{}' already connected",
                launcher_name, hostname, user_id, existing_name
            );
            let _ = ws_sender
                .send(ServerToLauncher::LauncherRegisterAck {
                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                    capabilities: Vec::new(),
                    success: false,
                    launcher_id,
                    fatal: true,
                    error: Some(format!(
                        "A launcher named '{}' is already connected from this host. \
                     Stop the existing instance before starting a new one.",
                        existing_name
                    )),
                    reject_reason: Some(LauncherRejectReason::DuplicateLauncher),
                })
                .await;
            return;
        }
    };

    crate::audit::observe(
        &app_state,
        Some(user_id),
        Some(launcher_id),
        crate::audit::Action::ComputerRegistered,
        "success",
        None,
    );

    let epoch = daemon_epoch.map(|epoch| LauncherEpoch {
        user: user_id,
        launcher: launcher_id,
        epoch,
    });
    if let Some(epoch) = epoch {
        let reconciled = app_state
            .with_db(move |conn| {
                let failed = launch_receipts::expire_previous_epoch(conn, epoch)?;
                if failed != 0 {
                    warn!(
                        failed,
                        "Previous launcher daemon exited before acknowledging launch results"
                    );
                }
                Ok(())
            })
            .await;
        if reconciled.is_err() {
            app_state
                .session_manager
                .unregister_launcher(&launcher_id, Some(connection_gen));
            return;
        }
    }

    // Send RegisterAck
    let _ = ws_sender
        .send(ServerToLauncher::LauncherRegisterAck {
            protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
            capabilities: launcher_server_capabilities(app_state.managed_human_checkpoints),
            success: true,
            launcher_id,
            error: None,
            fatal: false,
            reject_reason: None,
        })
        .await;

    let mut token_refresh_old_id = pending_token_refresh
        .as_ref()
        .map(|refresh| refresh.old_token_id);
    if let Some(refresh) = pending_token_refresh {
        if tx_for_sync
            .send(ServerToLauncher::TokenRefresh {
                auth_token: refresh.auth_token,
            })
            .is_err()
        {
            warn!("Failed to queue token refresh for launcher {}", launcher_id);
        }
    }

    info!(
        "Launcher '{}' registered for user {}",
        launcher_name, user_id
    );

    let state = app_state.clone();
    if let Ok(continuations) = app_state
        .db_pool
        .run_db_work(move || {
            crate::handlers::scheduled_tasks::send_initial_schedule_sync(
                &state,
                user_id,
                launcher_id,
                &hostname,
                &launcher_name,
            );
            super::continuations::load_scheduled_continuations(&state.db_pool, launcher_id, user_id)
        })
        .await
    {
        let _ = tx_for_sync.send(ServerToLauncher::ContinuationSync { continuations });
    }

    // Main message loop
    loop {
        tokio::select! {
            // Messages from the launcher
            result = ws_receiver.recv() => {
                match result {
                    Some(Ok(msg)) => {
                        // Liveness stamp: any decodable inbound frame proves
                        // the transport is alive (see liveness.rs).
                        app_state.session_manager.touch_launcher(&launcher_id);
                        let token_refresh_ack_old_id =
                            if matches!(&msg, LauncherToServer::TokenRefreshAck) {
                                token_refresh_old_id.take()
                            } else {
                                token_refresh_old_id
                            };
                        let state = app_state.clone();
                        let frame_cancel = cancel.clone();
                        let live_only = matches!(msg, LauncherToServer::ProxyLog { .. });
                        let handle_frame = move || {
                            if !frame_cancel.is_cancelled() {
                                handle_launcher_message(
                                    msg, launcher_id, user_id, connection_gen,
                                    token_refresh_ack_old_id, epoch, &state,
                                );
                            }
                        };
                        if live_only {
                            handle_frame();
                        } else if let Err(error) = app_state.db_pool.run_db_work(handle_frame).await {
                            tracing::error!(?error, "Launcher frame worker failed");
                            lifetime.reason = "database_worker_failed";
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        lifetime.receive_error(&e);
                        tracing::debug!("Launcher websocket receive error: {}", e);
                        continue;
                    }
                    None => {
                        break;
                    }
                }
            }

            // Messages to forward to the launcher
            Some(msg) = rx.recv() => {
                if ws_sender.send(msg).await.is_err() {
                    lifetime.reason = "write_failed";
                    break;
                }
            }

            // Evicted by the SessionManager (dead channel / half-open
            // socket, #1256): close the transport so the launcher's
            // reconnect logic takes over.
            _ = cancel.cancelled() => {
                lifetime.reason = "server_closed";
                break;
            }
        }
    }

    // Generation-guarded: a reconnect reuses the same launcher_id, so this
    // stale socket's cleanup must not remove the successor's registration.
    app_state
        .session_manager
        .unregister_launcher(&launcher_id, Some(connection_gen));
}

fn get_dev_user_id(app_state: &AppState) -> Option<Uuid> {
    let mut conn = app_state.db_pool.get().ok()?;
    crate::auth::dev_user(&mut conn).ok().map(|user| user.id)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod owner_relay_tests;
