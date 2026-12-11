use axum::extract::ws::WebSocket;
use diesel::prelude::*;
use shared::{
    LauncherEndpoint, LauncherRejectReason, LauncherToServer, ServerToClient, ServerToLauncher,
    SessionStatus,
};
use std::sync::Arc;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{EnqueueInput, LauncherConnection};
use crate::{
    db::launch_receipts::{self, LauncherEpoch, Receipt},
    handlers::proxy_tokens::{
        issue_proxy_token, verify_and_get_user_with_token, TokenPersist, VerifiedProxyToken,
    },
    schema::proxy_auth_tokens,
    AppState,
};

fn discard_scheduled_session(
    mode: Option<shared::SessionMode>,
    outcome: shared::api::ScheduledRunOutcome,
) -> bool {
    mode == Some(shared::SessionMode::Fresh)
        && outcome == shared::api::ScheduledRunOutcome::Finished
}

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

const LAUNCHER_TOKEN_TTL_DAYS: u32 = 30;
const TOKEN_REFRESH_GRACE_MINUTES: i64 = 10;
const TOKEN_REFRESH_MINT_COOLDOWN_HOURS: i64 = 1;

struct PendingTokenRefresh {
    old_token_id: Uuid,
    auth_token: String,
}

fn launcher_token_needs_refresh(
    created_at: chrono::NaiveDateTime,
    expires_at: Option<chrono::NaiveDateTime>,
    now: chrono::NaiveDateTime,
) -> bool {
    let Some(expires_at) = expires_at else {
        return true;
    };

    let lifetime_secs = expires_at.signed_duration_since(created_at).num_seconds();
    if lifetime_secs <= 0 {
        return true;
    }

    let age_secs = now.signed_duration_since(created_at).num_seconds().max(0);
    age_secs >= lifetime_secs / 2
}

fn token_grace_expires_at(now: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    now + chrono::Duration::minutes(TOKEN_REFRESH_GRACE_MINUTES)
}

fn recent_refresh_cutoff(now: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    now - chrono::Duration::hours(TOKEN_REFRESH_MINT_COOLDOWN_HOURS)
}

fn maybe_issue_launcher_token_refresh(
    app_state: &AppState,
    conn: &mut diesel::PgConnection,
    verified: &VerifiedProxyToken,
) -> Option<PendingTokenRefresh> {
    let now = chrono::Utc::now().naive_utc();
    if !launcher_token_needs_refresh(verified.token.created_at, verified.token.expires_at, now) {
        return None;
    }

    match launcher_recently_minted_same_name_token(conn, verified, now) {
        Ok(true) => {
            info!(
                "Skipping launcher token refresh for user {} token {}: same-name token minted within {}h",
                verified.user_id,
                verified.token.id,
                TOKEN_REFRESH_MINT_COOLDOWN_HOURS
            );
            return None;
        }
        Ok(false) => {}
        Err(e) => {
            warn!(
                "Could not check launcher token refresh cooldown for user {} token {}: {}",
                verified.user_id, verified.token.id, e
            );
            return None;
        }
    }

    match issue_proxy_token(
        conn,
        app_state.jwt_secret.as_bytes(),
        verified.user_id,
        TokenPersist::Create {
            name: &verified.token.name,
        },
        Some(LAUNCHER_TOKEN_TTL_DAYS),
    ) {
        Ok(issued) => {
            info!(
                "Issued refreshed launcher token row {} for user {} (old row {})",
                issued.row_id, verified.user_id, verified.token.id
            );
            Some(PendingTokenRefresh {
                old_token_id: verified.token.id,
                auth_token: issued.token,
            })
        }
        Err(e) => {
            warn!(
                "Launcher token refresh skipped for user {} token {}: {:?}",
                verified.user_id, verified.token.id, e
            );
            None
        }
    }
}

fn launcher_recently_minted_same_name_token(
    conn: &mut diesel::PgConnection,
    verified: &VerifiedProxyToken,
    now: chrono::NaiveDateTime,
) -> Result<bool, diesel::result::Error> {
    let cutoff = recent_refresh_cutoff(now);
    proxy_auth_tokens::table
        .filter(proxy_auth_tokens::user_id.eq(verified.user_id))
        .filter(proxy_auth_tokens::name.eq(&verified.token.name))
        .filter(proxy_auth_tokens::revoked.eq(false))
        .filter(proxy_auth_tokens::id.ne(verified.token.id))
        .filter(proxy_auth_tokens::created_at.ge(cutoff))
        .select(proxy_auth_tokens::id)
        .first::<Uuid>(conn)
        .optional()
        .map(|row| row.is_some())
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

fn grace_old_launcher_token(app_state: &AppState, token_id: Uuid) {
    let Ok(mut conn) = app_state.db_pool.get() else {
        warn!(
            "Could not grace old launcher token {}: database pool unavailable",
            token_id
        );
        return;
    };
    let expires_at = token_grace_expires_at(chrono::Utc::now().naive_utc());
    match diesel::update(
        proxy_auth_tokens::table
            .filter(proxy_auth_tokens::id.eq(token_id))
            .filter(proxy_auth_tokens::revoked.eq(false)),
    )
    .set(proxy_auth_tokens::expires_at.eq(Some(expires_at)))
    .execute(&mut conn)
    {
        Ok(0) => warn!(
            "Launcher token refresh ack referenced unknown/revoked token {}",
            token_id
        ),
        Ok(_) => info!(
            "Old launcher token {} now expires after {} minute grace",
            token_id, TOKEN_REFRESH_GRACE_MINUTES
        ),
        Err(e) => warn!("Failed to grace old launcher token {}: {}", token_id, e),
    }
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
                    // Token checks are synchronous DB work; see `run_blocking`.
                    let auth = super::run_blocking(|| {
                        let Ok(mut conn) = app_state.db_pool.get() else {
                            return LauncherAuth::DatabaseError;
                        };
                        match verify_and_get_user_with_token(&app_state, &mut conn, token) {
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
                                    &app_state, &mut conn, &verified,
                                );
                                LauncherAuth::Verified(verified.user_id, refresh)
                            }
                            Err(crate::errors::AppError::ServiceUnavailable(_)) => {
                                LauncherAuth::Unavailable
                            }
                            Err(_) if app_state.dev_mode => {
                                LauncherAuth::DevFallback(get_dev_user_id(&app_state))
                            }
                            Err(_) => LauncherAuth::Rejected,
                        }
                    });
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
                    match super::run_blocking(|| get_dev_user_id(&app_state)) {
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
        let reconciled = app_state.conn().and_then(|mut conn| {
            let failed = launch_receipts::expire_previous_epoch(&mut conn, epoch)?;
            if failed != 0 {
                warn!(
                    failed,
                    "Previous launcher daemon exited before acknowledging launch results"
                );
            }
            Ok(())
        });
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

    // Send initial ScheduleSync with the user's scheduled tasks
    // Both read the DB synchronously; see `run_blocking`.
    let continuation_configs = super::run_blocking(|| {
        crate::handlers::scheduled_tasks::send_initial_schedule_sync(
            &app_state,
            user_id,
            launcher_id,
            &hostname,
            &launcher_name,
        );
        super::continuations::load_scheduled_continuations(&app_state.db_pool, launcher_id, user_id)
    });
    let _ = tx_for_sync.send(ServerToLauncher::ContinuationSync {
        continuations: continuation_configs,
    });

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
                        // Message handling is synchronous DB work; see `run_blocking`.
                        super::run_blocking(|| {
                            handle_launcher_message(
                                msg,
                                launcher_id,
                                user_id,
                                connection_gen,
                                token_refresh_ack_old_id,
                                epoch,
                                &app_state,
                            )
                        });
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

/// Verify that this launcher is authorized to mutate `session_id`. A
/// session is mutable by a launcher iff (a) the session's owner matches
/// the launcher's authenticated user, AND (b) the session was spawned
/// by this very launcher (matching `launcher_id`).
///
/// Without this check, a compromised or buggy launcher could pass any
/// session UUID and the backend would happily inject input into it or
/// delete it (see #782). Returns `Ok(Session)` if authorized, else logs
/// a warn with all the IDs for forensics and returns `Err(())`.
fn authorize_launcher_session(
    db_conn: &mut diesel::PgConnection,
    launcher_id: Uuid,
    user_id: Uuid,
    session_id: Uuid,
) -> Result<crate::models::Session, ()> {
    use crate::schema::sessions;
    let session = sessions::table
        .find(session_id)
        .first::<crate::models::Session>(db_conn)
        .map_err(|e| {
            warn!(
                "Launcher {} (user {}) referenced unknown session {}: {}",
                launcher_id, user_id, session_id, e
            );
        })?;

    if session.user_id != user_id {
        warn!(
            "Launcher {} (user {}) attempted to act on session {} owned by user {} — denied",
            launcher_id, user_id, session_id, session.user_id
        );
        return Err(());
    }

    if session.launcher_id != Some(launcher_id) {
        warn!(
            "Launcher {} (user {}) attempted to act on session {} spawned by launcher {:?} — denied",
            launcher_id, user_id, session_id, session.launcher_id
        );
        return Err(());
    }

    Ok(session)
}

fn send_launch_receipt(
    app: &AppState,
    launcher_id: Uuid,
    request_id: Uuid,
    receipt: Result<Receipt, crate::errors::AppError>,
) {
    use shared::DurableLaunchResult;
    let result = match receipt {
        Ok(Receipt::Spawned(session_id)) => DurableLaunchResult::Spawned { session_id },
        Ok(Receipt::Failed | Receipt::Rejected) => DurableLaunchResult::Failed,
        _ => DurableLaunchResult::Retry,
    };
    app.session_manager.send_to_launcher(
        &launcher_id,
        ServerToLauncher::LaunchOperationReceipt { request_id, result },
    );
}

fn apply_scheduled_firing(
    app: &AppState,
    firing: crate::scheduled_runs::ScheduledInputOperation,
    connection_gen: u64,
    content: String,
) -> Result<i64, crate::errors::AppError> {
    use crate::{
        errors::AppError,
        schema::{scheduled_task_runs, scheduled_tasks},
    };

    let mut conn = app.conn()?;
    if let Some(seq) = firing.receipt(&mut conn)? {
        return Ok(seq);
    }
    let session =
        authorize_launcher_session(&mut conn, firing.launcher, firing.user, firing.session)
            .map_err(|()| AppError::Forbidden)?;
    let task_id = session.scheduled_task_id.ok_or(AppError::Forbidden)?;
    let Some((report_required, closed)) = scheduled_task_runs::table
        .find(firing.run_id)
        .filter(scheduled_task_runs::session_id.eq(firing.session))
        .filter(scheduled_task_runs::user_id.eq(firing.user))
        .filter(scheduled_task_runs::task_id.eq(task_id))
        .select((
            scheduled_task_runs::report_required,
            scheduled_task_runs::ended_at.is_not_null(),
        ))
        .first::<(bool, bool)>(&mut conn)
        .optional()?
    else {
        return Err(AppError::ServiceUnavailable(
            "Scheduled run start is not recorded yet",
        ));
    };
    if closed {
        return Err(AppError::Forbidden);
    }
    let continues = scheduled_tasks::table
        .find(task_id)
        .select(scheduled_tasks::session_mode)
        .first::<String>(&mut conn)?
        .parse()
        == Ok(shared::SessionMode::Continue);
    drop(conn);

    let run = super::session_manager::ScheduledInputRun {
        launcher: firing.launcher,
        generation: connection_gen,
        id: firing.run_id,
        continues,
        report_required,
    };
    let content = if report_required {
        format!(
            "{content}

{}",
            shared::api::scheduled_report_instructions(run.id)
        )
    } else {
        content
    };
    app.session_manager
        .set_last_input_sender(firing.session, firing.user, "Scheduler".into());
    let outcome = app.session_manager.enqueue_scheduled_firing(
        &app.db_pool,
        EnqueueInput {
            content: shared::PortalMessage::automated_prompt(content).to_json(),
            send_mode: None,
            reasoning_effort: None,
            client_msg_id: None,
        },
        run,
        firing,
    )?;
    Ok(outcome.seq)
}

fn handle_launcher_message(
    msg: LauncherToServer,
    launcher_id: Uuid,
    user_id: Uuid,
    connection_gen: u64,
    token_refresh_old_id: Option<Uuid>,
    epoch: Option<LauncherEpoch>,
    app_state: &AppState,
) {
    let durable_hash = match &msg {
        LauncherToServer::RequestLaunch { durable: true, .. } => {
            use sha2::{Digest, Sha256};
            serde_json::to_vec(&msg).ok().map(Sha256::digest)
        }
        _ => None,
    };
    match msg {
        LauncherToServer::TokenRefreshAck => {
            if let Some(old_token_id) = token_refresh_old_id {
                grace_old_launcher_token(app_state, old_token_id);
            } else {
                warn!(
                    "Launcher {} sent TokenRefreshAck without a pending refresh",
                    launcher_id
                );
            }
        }
        LauncherToServer::LaunchSessionResult {
            durable,
            request_id,
            success,
            session_id,
            pid,
            ref error,
        } => {
            if durable {
                let Some(epoch) = epoch.filter(|_| {
                    app_state
                        .session_manager
                        .launcher_generation_matches(launcher_id, connection_gen)
                }) else {
                    return;
                };
                let result = app_state.conn().and_then(|mut conn| {
                    Ok(launch_receipts::finish(
                        &mut conn,
                        epoch,
                        request_id,
                        session_id.filter(|_| success),
                    )?)
                });
                let confirmed = match &result {
                    Ok(Receipt::Spawned(stored)) => success && Some(*stored) == session_id,
                    Ok(Receipt::Failed) => !success,
                    _ => false,
                };
                send_launch_receipt(app_state, launcher_id, request_id, result);
                if !confirmed {
                    return;
                }
            }
            let desired_session_id = app_state.session_manager.take_launch_session(request_id);
            if success {
                info!(
                    "Launch succeeded: request={}, session={:?}, pid={:?}",
                    request_id, session_id, pid
                );
            } else {
                warn!("Launch failed: request={}, error={:?}", request_id, error);
                if let Some(session_id) = desired_session_id {
                    if let Ok(mut conn) = app_state.db_pool.get() {
                        use crate::schema::sessions;
                        use diesel::prelude::*;
                        if let Err(e) =
                            crate::handlers::session_spawn::launch_failed(&mut conn, session_id)
                        {
                            warn!(
                                "{}: launch failure: {}",
                                crate::markers::SPAWN_LIFECYCLE_FAILED,
                                e
                            );
                        }
                        // Read prior status + name so we only push on a genuine
                        // active → disconnected drop (mobile-apps plan §8.1); a
                        // launch failure on a not-yet-active session is not a
                        // "your running session dropped" event.
                        let prior: Option<(String, String)> = sessions::table
                            .find(session_id)
                            .select((sessions::status, sessions::session_name))
                            .first::<(String, String)>(&mut conn)
                            .ok();
                        // Record the failure WITHOUT pausing. Pausing here used
                        // to wedge the session permanently: `paused` doubles as
                        // the user's "don't relaunch" flag, and reconcile only
                        // ever relaunches `paused = false` sessions, so a single
                        // transient launch failure removed the session from
                        // reconcile forever (#1045). Instead we bump a failure
                        // counter and timestamp; reconcile keeps retrying with
                        // exponential backoff, and a successful registration
                        // resets the counter.
                        if let Err(e) = diesel::update(sessions::table.find(session_id))
                            .set((
                                sessions::launch_failure_count
                                    .eq(sessions::launch_failure_count + 1),
                                sessions::last_launch_attempt_at.eq(diesel::dsl::now),
                                sessions::status.eq(SessionStatus::Disconnected.as_str()),
                                // Release the launch lease so backoff (above) is
                                // the sole gate on the next retry.
                                sessions::launch_lease_until.eq(None::<chrono::NaiveDateTime>),
                                sessions::updated_at.eq(diesel::dsl::now),
                            ))
                            .execute(&mut conn)
                        {
                            warn!("Failed to record launch failure for {}: {}", session_id, e);
                        } else {
                            super::member_status::notify_members_not_running(
                                &app_state.session_manager,
                                &mut conn,
                                session_id,
                                Some(user_id),
                            );
                            if let Some((status, session_name)) = prior {
                                if status == SessionStatus::Active.as_str() {
                                    app_state.notifications.emit(
                                        crate::push::NotificationEvent::SessionDisconnected {
                                            session_id,
                                            session_name,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
            // Forward to the owner's web clients. A failed launch may not
            // name its session, but the request does: say which one failed.
            app_state.session_manager.broadcast_to_user(
                &user_id,
                ServerToClient::LaunchSessionResult {
                    request_id,
                    success,
                    session_id: session_id.or(desired_session_id),
                    pid,
                    error: error.clone(),
                },
            );
        }
        LauncherToServer::LauncherHeartbeat {
            running_sessions,
            system,
            ..
        } => {
            if !app_state.session_manager.update_launcher_running_sessions(
                launcher_id,
                connection_gen,
                running_sessions.clone(),
            ) {
                return;
            }
            app_state.session_manager.retry_scheduled_stops(
                launcher_id,
                connection_gen,
                &running_sessions,
                &app_state.db_pool,
            );
            if let Some(sample) = system {
                tracing::debug!(%launcher_id, cpu = sample.host_cpu_percent, "launcher heartbeat sample");
                app_state
                    .session_manager
                    .update_launcher_system(launcher_id, sample);
                crate::service_stats::push_to_user(app_state, user_id);
            }
            // Echo the heartbeat so a launcher that supports it can detect a
            // half-open control socket and reconnect (#1366). Gated on the
            // capability so older launchers never receive an undecodable frame.
            if app_state.session_manager.launcher_supports_capability(
                launcher_id,
                shared::LAUNCHER_CAPABILITY_HEARTBEAT_ACK,
            ) {
                app_state
                    .session_manager
                    .send_to_launcher(&launcher_id, ServerToLauncher::LauncherHeartbeatAck);
            }
            reconcile_desired_sessions(app_state, launcher_id, user_id);
        }
        LauncherToServer::SystemStats { sample, .. } => {
            tracing::debug!(%launcher_id, cpu = sample.host_cpu_percent, "launcher system sample");
            if app_state
                .session_manager
                .update_launcher_system(launcher_id, sample)
            {
                crate::service_stats::push_to_user(app_state, user_id);
            }
        }
        LauncherToServer::ProxyLog {
            session_id,
            level,
            ref message,
            ..
        } => match level.as_str() {
            "error" => tracing::error!(session_id = %session_id, "[proxy] {}", message),
            "warn" => tracing::warn!(session_id = %session_id, "[proxy] {}", message),
            "debug" => tracing::debug!(session_id = %session_id, "[proxy] {}", message),
            _ => tracing::info!(session_id = %session_id, "[proxy] {}", message),
        },
        LauncherToServer::SessionExited {
            session_id,
            exit_code,
            reason,
            scheduled_run_id,
        } => {
            info!(
                "Proxy exited: session={}, code={:?}, reason={:?}",
                session_id, exit_code, reason
            );
            if let Ok(mut conn) = app_state.db_pool.get() {
                if let Some(run_id) = scheduled_run_id {
                    if authorize_launcher_session(&mut conn, launcher_id, user_id, session_id)
                        .is_ok()
                    {
                        app_state.session_manager.observe_scheduled_exit(
                            session_id,
                            launcher_id,
                            run_id,
                        );
                    }
                }
                // The proxy holding this session's token has exited; revoke the
                // token so it can't be reused. A resume mints a fresh one. See #932.
                crate::handlers::proxy_tokens::revoke_tokens_for_session(&mut conn, session_id);
                // Throttle crash loops: a session that registered then exited
                // near-instantly, or whose resume target was gone, bumps the
                // launch-failure counter so reconcile backs off; a healthy run
                // resets it. See #1045 and the crash-loop investigation.
                record_exit_for_backoff(&mut conn, session_id, reason);
            }
            app_state.session_manager.broadcast_to_user(
                &user_id,
                ServerToClient::SessionExited {
                    session_id,
                    exit_code,
                    reason: Some(reason),
                },
            );
        }
        LauncherToServer::ListDirectoriesResult { request_id, .. } => {
            app_state.session_manager.complete_launcher_request(
                super::LauncherRpcKind::Directory,
                request_id,
                msg,
            );
        }
        LauncherToServer::SessionPluginsResult { request_id, .. }
        | LauncherToServer::SummarizeResult { request_id, .. }
        | LauncherToServer::PluginResult { request_id, .. }
        | LauncherToServer::ProbeAgentsResult { request_id, .. }
        | LauncherToServer::ExternalSessionsResult { request_id, .. }
        | LauncherToServer::PrepareSessionImportResult { request_id, .. }
        | LauncherToServer::PrepareSessionRestoreResult { request_id, .. }
        | LauncherToServer::CheckHistoryRestoreResult { request_id, .. } => {
            app_state.session_manager.complete_launcher_request(
                super::LauncherRpcKind::Agent,
                request_id,
                msg,
            );
        }
        LauncherToServer::AgentLoginStartResult { request_id, .. }
        | LauncherToServer::AgentLoginOutcomeResult { request_id, .. }
        | LauncherToServer::InstallAgentResult { request_id, .. } => {
            // Same request/response correlation as the probe path.
            app_state.session_manager.complete_launcher_request(
                super::LauncherRpcKind::Agent,
                request_id,
                msg,
            );
        }
        LauncherToServer::RequestLaunch {
            durable,
            request_id,
            working_directory,
            session_name,
            claude_args,
            agent_type,
            scheduled_task_id,
            last_session_id,
            continuation_id,
            worktree,
        } => {
            info!(
                "Launcher requested launch: dir={}, name={:?}",
                working_directory, session_name
            );

            let operation_epoch = if durable {
                let Some((epoch, hash)) = epoch.zip(durable_hash) else {
                    return;
                };
                if !app_state
                    .session_manager
                    .launcher_generation_matches(launcher_id, connection_gen)
                {
                    return;
                }
                let state = app_state.conn().and_then(|mut conn| {
                    Ok(launch_receipts::accept(
                        &mut conn, epoch, request_id, &hash,
                    )?)
                });
                if !matches!(state, Ok(Receipt::Pending)) {
                    send_launch_receipt(app_state, launcher_id, request_id, state);
                    return;
                }
                Some(epoch)
            } else {
                None
            };
            let fail_operation = || {
                if let Some(epoch) = operation_epoch {
                    let result = app_state.conn().and_then(|mut conn| {
                        Ok(launch_receipts::finish(&mut conn, epoch, request_id, None)?)
                    });
                    send_launch_receipt(app_state, launcher_id, request_id, result);
                }
            };
            if scheduled_task_id.is_none() {
                if let Some(session_id) = last_session_id {
                    match get_session_paused(app_state, session_id, user_id) {
                        Ok(Some(true)) => {
                            info!(
                                "Skipping launcher auto-resume for paused session {}",
                                session_id
                            );
                            if let Some(continuation_id) = continuation_id {
                                super::continuations::mark_continuation_dropped(
                                    app_state,
                                    launcher_id,
                                    user_id,
                                    continuation_id,
                                    session_id,
                                    "session was paused before continuation relaunch".to_string(),
                                );
                            }
                            fail_operation();
                            return;
                        }
                        Ok(Some(false)) => {}
                        Ok(None) => {
                            info!(
                                "Skipping launcher auto-resume for deleted session {}",
                                session_id
                            );
                            if let Some(continuation_id) = continuation_id {
                                super::continuations::mark_continuation_dropped(
                                    app_state,
                                    launcher_id,
                                    user_id,
                                    continuation_id,
                                    session_id,
                                    "session was deleted before continuation relaunch".to_string(),
                                );
                            }
                            fail_operation();
                            return;
                        }
                        Err(e) => {
                            warn!(
                                "Failed to check pause state for session {} before launch: {}",
                                session_id, e
                            );
                        }
                    }
                }
            }
            match crate::handlers::launchers::mint_launch_token(app_state, user_id) {
                Ok(auth_token) => {
                    let launch_msg = ServerToLauncher::LaunchSession {
                        launch_epoch: operation_epoch.map(|owner| owner.epoch),
                        plugin_selection: None,
                        history_restore: None,
                        request_id,
                        user_id,
                        auth_token,
                        working_directory,
                        session_name,
                        claude_args,
                        agent_type,
                        scheduled_task_id,
                        resume_session_id: last_session_id,
                        // Scheduler/continuation relaunch of a prior session.
                        resume: Some(true),
                        create_worktree: !matches!(&worktree, shared::WorktreeMode::None),
                        worktree_branch: worktree
                            .branch()
                            .map(str::to_string)
                            .or_else(|| scheduled_task_id.map(|id| format!("sched-{id}"))),
                        scratch_worktree: matches!(&worktree, shared::WorktreeMode::Scratch { .. }),
                        fork_from_session_id: None,
                        fork_point_turn_id: None,
                    };
                    if !app_state
                        .session_manager
                        .send_to_launcher(&launcher_id, launch_msg)
                    {
                        error!(
                            "Failed to send LaunchSession back to launcher {}",
                            launcher_id
                        );
                    }
                }
                Err(status) => {
                    fail_operation();
                    error!(
                        "Failed to mint token for launcher RequestLaunch: {:?}",
                        status
                    );
                }
            }
        }
        LauncherToServer::InjectInput {
            session_id,
            content,
            scheduled_run_id,
        } => {
            info!(
                "InjectInput for session {} from launcher {}",
                session_id, launcher_id
            );

            let Ok(mut db_conn) = app_state.db_pool.get() else {
                return;
            };

            // Ownership precheck: only this launcher (for its own user) may
            // inject input into a session it itself spawned. See #782.
            let Ok(session) =
                authorize_launcher_session(&mut db_conn, launcher_id, user_id, session_id)
            else {
                return;
            };
            let scheduled_run =
                if let Some((id, task_id)) = scheduled_run_id.zip(session.scheduled_task_id) {
                    use crate::schema::scheduled_tasks;
                    let Ok((report_required, _)) =
                        crate::scheduled_runs::report_state(&mut db_conn, id)
                    else {
                        return;
                    };
                    let continues = scheduled_tasks::table
                        .find(task_id)
                        .select(scheduled_tasks::session_mode)
                        .first::<String>(&mut db_conn)
                        .is_ok_and(|mode| mode.parse() == Ok(shared::SessionMode::Continue));
                    Some(super::session_manager::ScheduledInputRun {
                        launcher: launcher_id,
                        generation: connection_gen,
                        id,
                        continues,
                        report_required,
                    })
                } else {
                    None
                };
            let content = match scheduled_run {
                Some(run) if run.report_required => {
                    format!(
                        "{content}\n\n{}",
                        shared::api::scheduled_report_instructions(run.id)
                    )
                }
                _ => content,
            };
            drop(db_conn);

            let session_key = session_id.to_string();
            let content_value = shared::PortalMessage::automated_prompt(content).to_json();

            // Set sender attribution to "Scheduler"
            app_state.session_manager.set_last_input_sender(
                session_id,
                user_id,
                "Scheduler".to_string(),
            );

            // Sequence, persist, and deliver through the shared input pipeline
            // (same as web-client and agent-messaging input) so the paths
            // can't drift in their seq/persist/deliver semantics (see
            // SessionManager::enqueue_input). `send_mode: None` persists the
            // `Normal` default. The typed envelope preserves automation
            // provenance through persistence and reconnect replay.
            app_state.session_manager.enqueue_input_with_run(
                &app_state.db_pool,
                &session_key,
                session_id,
                EnqueueInput {
                    content: content_value,
                    send_mode: None,
                    reasoning_effort: None,
                    client_msg_id: None,
                },
                scheduled_run,
            );
        }
        LauncherToServer::ApplyScheduledInput {
            operation_id,
            run_id,
            session_id,
            content,
        } => {
            use crate::errors::AppError;
            use shared::LauncherInputReceipt;

            let receipt = match apply_scheduled_firing(
                app_state,
                crate::scheduled_runs::ScheduledInputOperation {
                    id: operation_id,
                    run_id,
                    launcher: launcher_id,
                    user: user_id,
                    session: session_id,
                },
                connection_gen,
                content,
            ) {
                Ok(seq) => LauncherInputReceipt::Applied { input_seq: seq },
                Err(AppError::Forbidden | AppError::NotFound(_) | AppError::Conflict(_)) => {
                    LauncherInputReceipt::Rejected
                }
                Err(_) => LauncherInputReceipt::Retry,
            };
            app_state.session_manager.send_to_launcher(
                &launcher_id,
                ServerToLauncher::ScheduledInputReceipt {
                    operation_id,
                    receipt,
                },
            );
        }
        LauncherToServer::ApplyContinuation {
            continuation_id,
            session_id,
        } => {
            use crate::errors::AppError;
            use shared::LauncherInputReceipt;

            let receipt = match app_state.session_manager.enqueue_continuation(
                &app_state.db_pool,
                session_id,
                super::continuations::ContinuationInput {
                    id: continuation_id,
                    launcher_id,
                    user_id,
                },
            ) {
                Ok(result) => LauncherInputReceipt::Applied {
                    input_seq: result.seq,
                },
                Err(AppError::Forbidden | AppError::NotFound(_)) => LauncherInputReceipt::Rejected,
                Err(_) => LauncherInputReceipt::Retry,
            };
            app_state.session_manager.send_to_launcher(
                &launcher_id,
                ServerToLauncher::ContinuationReceipt {
                    continuation_id,
                    receipt,
                },
            );
        }
        LauncherToServer::ContinuationFired {
            continuation_id,
            session_id,
        } => {
            super::continuations::mark_continuation_fired(
                app_state,
                launcher_id,
                user_id,
                continuation_id,
                session_id,
            );
        }
        LauncherToServer::ContinuationDropped {
            continuation_id,
            session_id,
            reason,
        } => {
            warn!(
                "Continuation {} for session {} dropped by launcher {}: {}",
                continuation_id, session_id, launcher_id, reason
            );
            super::continuations::mark_continuation_dropped(
                app_state,
                launcher_id,
                user_id,
                continuation_id,
                session_id,
                reason,
            );
        }
        LauncherToServer::ScheduledRunStarted {
            report_required,
            task_id,
            session_id,
            run_id,
        } => {
            info!(
                "Scheduled run started: task={}, session={}, run={:?}",
                task_id, session_id, run_id
            );
            let Ok(mut db_conn) = app_state.db_pool.get() else {
                return;
            };
            // Same precheck as completion: the session must be this
            // launcher's and spawned for this exact task.
            let Ok(session) =
                authorize_launcher_session(&mut db_conn, launcher_id, user_id, session_id)
            else {
                return;
            };
            if session.scheduled_task_id != Some(task_id) {
                warn!(
                    "Launcher {} (user {}) reported ScheduledRunStarted with task {} \
                     for session {} (its scheduled_task_id is {:?}) — denied",
                    launcher_id, user_id, task_id, session_id, session.scheduled_task_id
                );
                return;
            }
            if let Err(e) = crate::scheduled_runs::record_started(
                &mut db_conn,
                user_id,
                task_id,
                session_id,
                run_id,
                report_required,
            ) {
                error!(
                    "Failed to record start of scheduled run for task {} session {}: {:?}",
                    task_id, session_id, e
                );
            }
        }
        LauncherToServer::ScheduledRunCompleted {
            task_id,
            session_id,
            run_id,
            exit_code,
            duration_secs,
            outcome,
            turns,
        } => {
            info!(
                "Scheduled run completed: task={}, session={}, exit={:?}, duration={}s, outcome={:?}",
                task_id, session_id, exit_code, duration_secs, outcome
            );

            // Auto-delete completed scheduled sessions to avoid cluttering the UI.
            // Costs are preserved in deleted_session_costs.
            let Ok(mut db_conn) = app_state.db_pool.get() else {
                return;
            };

            // Ownership precheck: only this launcher (for its own user) may
            // mark its own scheduled run complete. The session must also have
            // been spawned for this exact task — otherwise a launcher could
            // pass a sibling user's session UUID with its own task_id. See #782.
            let session =
                match authorize_launcher_session(&mut db_conn, launcher_id, user_id, session_id) {
                    Ok(s) => s,
                    Err(_) => return,
                };

            if session.scheduled_task_id != Some(task_id) {
                warn!(
                    "Launcher {} (user {}) reported ScheduledRunCompleted with task {} \
                     for session {} (its scheduled_task_id is {:?}) — denied",
                    launcher_id, user_id, task_id, session_id, session.scheduled_task_id
                );
                return;
            }

            app_state
                .session_manager
                .remove_scheduled_run(session_id, launcher_id, run_id);

            let task_settings = {
                use crate::schema::scheduled_tasks;
                scheduled_tasks::table
                    .filter(scheduled_tasks::id.eq(task_id))
                    .filter(scheduled_tasks::user_id.eq(user_id))
                    .select((
                        scheduled_tasks::session_mode,
                        scheduled_tasks::max_runtime_minutes,
                    ))
                    .first::<(String, i32)>(&mut db_conn)
                    .ok()
            };

            // Record the run before the session goes: its turn metrics are
            // the evidence for how the run ended.
            let completed = crate::scheduled_runs::CompletedRun {
                user_id,
                task_id,
                session_id,
                run_id,
                exit_code,
                duration_secs,
                outcome,
                turns,
                max_runtime_minutes: task_settings.as_ref().map_or(0, |s| s.1),
            };
            // Only a completion that closed this run may delete its session:
            // a replayed or stale report, or a failed write, leaves the
            // transcript in place.
            let outcome = match crate::scheduled_runs::record_completed(&mut db_conn, &completed) {
                Ok(Some(outcome)) => {
                    info!(
                        "Scheduled run outcome: task={}, session={}, outcome={}",
                        task_id,
                        session_id,
                        outcome.as_str()
                    );
                    outcome
                }
                Ok(None) => {
                    info!(
                        "No open scheduled run to close for task {} session {} (run {:?})",
                        task_id, session_id, run_id
                    );
                    return;
                }
                Err(e) => {
                    error!(
                        "Failed to record scheduled run outcome for task {} session {}: {:?}",
                        task_id, session_id, e
                    );
                    return;
                }
            };

            // Continue-mode sessions are needed for resume. Preserve fresh
            // runs with unsuccessful or unknown outcomes for investigation
            // through Recent Runs. Only confirmed fresh success is disposable.
            let mode = task_settings.and_then(|(mode, _)| mode.parse().ok());
            if !discard_scheduled_session(mode, outcome) {
                return;
            }

            if let Err(e) = super::super::helpers::delete_session_with_data(
                &mut db_conn,
                &session,
                true,
                &app_state.session_manager,
            ) {
                error!(
                    "Failed to auto-delete scheduled session {}: {:?}",
                    session_id, e
                );
            } else {
                info!("Auto-deleted completed scheduled session {}", session_id);
            }
        }
        LauncherToServer::LauncherRegister { .. } => {}
    }
}

fn get_session_paused(
    app_state: &AppState,
    session_id: Uuid,
    user_id: Uuid,
) -> Result<Option<bool>, String> {
    use crate::schema::sessions;

    let mut conn = app_state.db_pool.get().map_err(|e| e.to_string())?;
    sessions::table
        .find(session_id)
        .filter(sessions::user_id.eq(user_id))
        .select(sessions::paused)
        .first::<bool>(&mut conn)
        .optional()
        .map_err(|e| e.to_string())
}

/// The sessions a launcher is expected to be running: everything owned by the
/// user on that launcher that has not been paused, superseded, or handed to the
/// scheduler.
///
/// `paused` is the do-not-relaunch flag. Stopping a session sets it (#1776) —
/// without that, a stopped session is still "desired" and the next heartbeat
/// starts it again. Closing a session deletes the row, so it leaves the desired
/// set by disappearing from it.
///
/// Shared with the tests so the relaunch predicate has exactly one definition.
pub(crate) fn load_desired_sessions(
    conn: &mut crate::db::DbConnection,
    user_id: Uuid,
    launcher_id: Uuid,
) -> diesel::QueryResult<Vec<crate::models::Session>> {
    use crate::models::Session;
    use crate::schema::sessions;
    use diesel::prelude::*;

    sessions::table
        .filter(sessions::user_id.eq(user_id))
        .filter(sessions::launcher_id.eq(launcher_id))
        .filter(sessions::paused.eq(false))
        .filter(sessions::scheduled_task_id.is_null())
        .filter(sessions::status.ne(SessionStatus::Replaced.as_str()))
        .select(Session::as_select())
        .load(conn)
}

fn reconcile_desired_sessions(app_state: &AppState, launcher_id: Uuid, user_id: Uuid) {
    use crate::models::Session;

    let running_sessions = app_state
        .session_manager
        .launcher_running_sessions(launcher_id);

    let Ok(mut conn) = app_state.db_pool.get() else {
        warn!("Failed to get DB connection for desired-session reconciliation");
        return;
    };

    let desired: Vec<Session> = match load_desired_sessions(&mut conn, user_id, launcher_id) {
        Ok(rows) => rows,
        Err(e) => {
            warn!(
                "Failed to load desired sessions for launcher {}: {}",
                launcher_id, e
            );
            return;
        }
    };

    let now = chrono::Utc::now().naive_utc();

    for session in desired {
        if session.history_restore.is_some()
            && !app_state.session_manager.launcher_supports_capability(
                launcher_id,
                shared::LAUNCHER_CAPABILITY_HISTORY_RESTORE,
            )
        {
            continue;
        }
        let history_restore = match crate::handlers::history_restore::launch_recipe(&session) {
            Ok(recipe) => recipe,
            Err(error) => {
                warn!(
                    "{}: session {}: {:?}",
                    crate::markers::HISTORY_RESTORE_INVALID,
                    session.id,
                    error
                );
                continue;
            }
        };
        // Skip sessions the launcher last reported as running. The launch lease
        // below (not the in-memory pending set) is the authoritative guard for
        // the in-flight window.
        if running_sessions.contains(&session.id) {
            continue;
        }

        // Back off relaunching sessions that have recently failed to launch.
        // Without this, a session that can never launch (e.g. a missing
        // working directory) would be relaunched on every heartbeat, minting
        // a fresh token each time (#1045). A successful registration resets
        // `launch_failure_count` to 0, so this only throttles the failing case.
        if let Some(last_attempt) = session.last_launch_attempt_at {
            let backoff = launch_backoff(session.launch_failure_count);
            if now < last_attempt + backoff {
                debug!(
                    "Reconcile skipping session {} on launcher {}: backoff \
                     (launch_failure_count={}, {}s until next attempt)",
                    session.id,
                    launcher_id,
                    session.launch_failure_count,
                    (last_attempt + backoff - now).num_seconds()
                );
                continue;
            }
        }

        // Atomically claim a short launch lease before sending. This conditional
        // UPDATE is the single source of truth for "a launch is in flight": only
        // one reconcile (across heartbeats, or even backend instances) can flip a
        // NULL/expired lease to a fresh deadline, so it closes the double-launch
        // race the eventually-consistent running/pending sets left open. The
        // lease self-expires (LAUNCH_LEASE_SECS), so a launcher that dies
        // mid-launch doesn't wedge the session out of reconcile — unlike the old
        // no-TTL pending set. Registration and launch-failure both clear it.
        let lease_until = now + chrono::Duration::seconds(LAUNCH_LEASE_SECS);
        match crate::db::session_lifecycle::claim_launch_lease(
            &mut conn,
            session.id,
            now,
            lease_until,
        ) {
            Ok(1) => {}
            Ok(_) => {
                debug!(
                    "Reconcile skipping session {} on launcher {}: launch lease held",
                    session.id, launcher_id
                );
                continue;
            }
            Err(e) => {
                warn!("Failed to claim launch lease for {}: {}", session.id, e);
                continue;
            }
        }

        let Ok(auth_token) = crate::handlers::launchers::mint_launch_token(app_state, user_id)
        else {
            warn!("Failed to mint token for desired session {}", session.id);
            continue;
        };

        let request_id = Uuid::new_v4();
        app_state
            .session_manager
            .register_launch_session(request_id, session.id);

        let claude_args = session.claude_args.0.clone();
        let agent_type = shared::AgentType::parse_or_default(&session.agent_type);

        let child_recipe =
            match crate::handlers::session_spawn::launch_recipe(&mut conn, session.id) {
                Ok(recipe) => recipe,
                Err(e) => {
                    warn!(
                        "{}: child recipe: {:?}",
                        crate::markers::SPAWN_LIFECYCLE_FAILED,
                        e
                    );
                    continue;
                }
            };
        let initial_child = child_recipe.as_ref().is_some_and(|(_, initial)| *initial);
        let child_worktree = child_recipe
            .as_ref()
            .filter(|(_, initial)| *initial)
            .map(|(r, _)| &r.launch.worktree);
        let pending_fork = session.fork_launch_pending;
        let create_worktree = (pending_fork && session.fork_create_worktree)
            || child_worktree.is_some_and(|w| !w.is_none());
        let resume = !initial_child && reconcile_resume_flag(pending_fork, session.input_seq);

        info!(
            "Reconcile relaunching session {} ({}) on launcher {}: {}, \
             launch_failure_count={}, dir={}",
            session.id,
            session.session_name,
            launcher_id,
            if pending_fork {
                "initial fork"
            } else if resume {
                "resume"
            } else {
                "fresh start (never messaged)"
            },
            session.launch_failure_count,
            session.working_directory
        );

        let launch_msg = ServerToLauncher::LaunchSession {
            launch_epoch: None,
            plugin_selection: child_recipe.as_ref().and_then(|(r, _)| r.plugins.clone()),
            history_restore: history_restore.map(Box::new),
            request_id,
            user_id,
            auth_token,
            working_directory: session.working_directory.clone(),
            session_name: Some(session.session_name.clone()),
            claude_args,
            agent_type,
            scheduled_task_id: None,
            resume_session_id: Some(session.id),
            resume: Some(resume),
            create_worktree,
            worktree_branch: child_worktree
                .and_then(|w| w.branch().map(str::to_string))
                .or_else(|| create_worktree.then(|| session.session_name.clone())),
            scratch_worktree: child_worktree
                .is_some_and(|w| matches!(w, shared::WorktreeMode::Scratch { .. })),
            fork_from_session_id: pending_fork
                .then_some(session.forked_from_session_id)
                .flatten(),
            fork_point_turn_id: pending_fork
                .then(|| session.fork_point_turn_id.clone())
                .flatten(),
        };

        if !app_state
            .session_manager
            .send_to_launcher(&launcher_id, launch_msg)
        {
            app_state.session_manager.cancel_launch_session(request_id);
            warn!(
                "Failed to send desired session {} to launcher {}",
                session.id, launcher_id
            );
        }
    }
}

/// Whether a reconcile relaunch should `--resume` the session or create it
/// fresh under the same id.
///
/// A desired fork may be reconciled before its first proxy registers (for
/// example after a backend restart); keep replaying the durable fork recipe
/// until registration clears `fork_launch_pending`. A session that has never
/// been sent any input (`input_seq == 0`) has no transcript to resume: claude
/// only writes one on the first turn. Resuming it anyway made the launcher
/// rotate to a fresh id, which minted a new session row on every heartbeat
/// until the launcher hit its session cap. Starting it fresh under the id the
/// row already has is exactly what the original dialog launch did.
fn reconcile_resume_flag(pending_fork: bool, input_seq: i64) -> bool {
    !pending_fork && input_seq > 0
}

/// Consecutive failed launches after which reconcile gives up and auto-pauses
/// the session instead of relaunching it forever. With the exponential backoff
/// below this is reached after the delay has already stretched to the 15-min
/// cap, so a genuinely-transient flap has had ample chance to recover first.
const LAUNCH_CRASHLOOP_GIVEUP: i32 = 10;

/// Whether an exit reason counts as a *launch failure* that should accrue
/// backoff (and, past [`LAUNCH_CRASHLOOP_GIVEUP`], auto-pause). `Completed`
/// resets; `Stopped` is a clean intentional exit. Everything else is a failure
/// — crucially including `Error` / `RegistrationRejected`, which a bad-auth 401
/// often surfaces as and which previously accrued nothing, letting a
/// permanently-unauthed session relaunch forever.
fn exit_is_launch_failure(reason: shared::SessionExitReason) -> bool {
    use shared::SessionExitReason::*;
    matches!(
        reason,
        CrashedEarly | ResumeTargetMissing | Error | RegistrationRejected
    )
}

/// Whether a session with this many consecutive failed launches should be
/// given up on (auto-paused) rather than retried again. Pure for unit testing.
fn crashloop_give_up(failure_count: i32) -> bool {
    failure_count >= LAUNCH_CRASHLOOP_GIVEUP
}

/// Adjust a session's launch-backoff state from why its proxy exited.
///
/// A healthy `Completed` run resets `launch_failure_count`; `Stopped` is
/// neutral; every other reason ([`exit_is_launch_failure`]) bumps the counter
/// so `launch_backoff` throttles the next relaunch. Once the counter reaches
/// [`LAUNCH_CRASHLOOP_GIVEUP`] the session is **auto-paused** (`paused = true`),
/// which drops it from the reconcile desired-set so it stops relaunching — the
/// hard give-up that stops a permanently-failing session (e.g. bad host
/// credentials) from flooding logs/DB forever. This is the counterpart to the
/// launch-failure bump in the `LaunchSessionResult` handler.
fn record_exit_for_backoff(
    conn: &mut diesel::PgConnection,
    session_id: Uuid,
    reason: shared::SessionExitReason,
) {
    use crate::schema::sessions;
    use diesel::prelude::*;
    use shared::SessionExitReason::Completed;

    if matches!(reason, Completed) {
        if let Err(e) = diesel::update(sessions::table.find(session_id))
            .set((
                sessions::launch_failure_count.eq(0),
                sessions::updated_at.eq(diesel::dsl::now),
            ))
            .execute(conn)
        {
            warn!(
                "Failed to reset launch backoff for session {}: {}",
                session_id, e
            );
        }
        return;
    }
    if !exit_is_launch_failure(reason) {
        return; // Stopped: an intentional exit, not a failure.
    }

    // Bump the failure counter and read back the new value in one round-trip.
    let bumped = diesel::update(sessions::table.find(session_id))
        .set((
            sessions::launch_failure_count.eq(sessions::launch_failure_count + 1),
            sessions::last_launch_attempt_at.eq(diesel::dsl::now),
            sessions::updated_at.eq(diesel::dsl::now),
        ))
        .returning(sessions::launch_failure_count)
        .get_result::<i32>(conn)
        .optional();
    let count = match bumped {
        Ok(Some(count)) => count,
        Ok(None) => return, // row deleted out from under us
        Err(e) => {
            warn!(
                "Failed to record exit backoff for session {}: {}",
                session_id, e
            );
            return;
        }
    };

    if crashloop_give_up(count) {
        // Give up: park the session so reconcile stops relaunching it. Idempotent
        // — once paused it isn't relaunched, so no further exits accrue.
        match diesel::update(sessions::table.find(session_id))
            .set((
                sessions::paused.eq(true),
                sessions::updated_at.eq(diesel::dsl::now),
            ))
            .execute(conn)
        {
            Ok(_) => warn!(
                "{} session {} auto-paused after {} consecutive failed launches (last exit: {:?})",
                crate::markers::SESSION_LAUNCH_CRASHLOOP_PAUSED,
                session_id,
                count,
                reason
            ),
            Err(e) => warn!(
                "Failed to auto-pause crash-looping session {}: {}",
                session_id, e
            ),
        }
    }
}

/// How long a reconcile launch lease is held before it self-expires. Covers the
/// window between sending `LaunchSession` and the proxy registering (or the
/// launch failing). Long enough to outlast a normal spawn+register, short enough
/// that a launcher dying mid-launch frees the session for retry promptly.
const LAUNCH_LEASE_SECS: i64 = 60;

/// Exponential backoff between relaunch attempts for a session that keeps
/// failing to launch: 30s, 1m, 2m, … capped at 15 minutes. `failure_count`
/// is the number of consecutive failures so far (0 means "never failed", so
/// no backoff). See #1045.
fn launch_backoff(failure_count: i32) -> chrono::Duration {
    if failure_count <= 0 {
        return chrono::Duration::zero();
    }
    // Cap the shift so `30 << n` can't overflow, then cap the result at 15min.
    let shift = (failure_count - 1).min(5) as u32;
    let secs = (30u64 << shift).min(900);
    chrono::Duration::seconds(secs as i64)
}

fn get_dev_user_id(app_state: &AppState) -> Option<Uuid> {
    let mut conn = app_state.db_pool.get().ok()?;
    crate::auth::dev_user(&mut conn).ok().map(|user| user.id)
}

#[cfg(test)]
#[test]
fn only_successful_fresh_runs_discard_the_transcript() {
    use shared::api::ScheduledRunOutcome::*;
    use shared::SessionMode::{Continue, Fresh};

    assert!(discard_scheduled_session(Some(Fresh), Finished));
    for outcome in [
        Errored,
        TimedOut,
        Crashed,
        Cancelled,
        Unknown,
        MissingReport,
    ] {
        assert!(!discard_scheduled_session(Some(Fresh), outcome));
    }
    assert!(!discard_scheduled_session(Some(Continue), Finished));
    assert!(!discard_scheduled_session(None, Finished));
}

#[cfg(test)]
mod tests {
    #[test]
    fn never_messaged_sessions_restart_fresh_instead_of_resuming() {
        use super::reconcile_resume_flag;
        assert!(
            !reconcile_resume_flag(true, 5),
            "pending fork replays the fork"
        );
        assert!(
            !reconcile_resume_flag(false, 0),
            "no input yet: nothing to resume"
        );
        assert!(reconcile_resume_flag(false, 1), "one turn in: resume it");
    }

    /// Stopping a session must take it out of the launcher's desired set.
    ///
    /// Regression for #1776: `stop_session` used to write `paused = false`,
    /// which is exactly what [`load_desired_sessions`] selects on, so the next
    /// heartbeat relaunched the session the user (or `agent-portal seppuku`)
    /// had just stopped.
    #[test]
    fn stopped_session_is_not_desired_but_a_running_one_is() {
        use super::load_desired_sessions;
        use crate::schema::sessions;
        use diesel::prelude::*;
        use uuid::Uuid;

        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");

        let owner = crate::test_support::insert_user(&mut conn, "stop_desired");
        let launcher_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        diesel::insert_into(sessions::table)
            .values((
                sessions::id.eq(session_id),
                sessions::user_id.eq(owner.id),
                sessions::session_name.eq("stop-vs-desired"),
                sessions::session_key.eq(session_id.to_string()),
                sessions::working_directory.eq("/tmp"),
                sessions::status.eq(shared::SessionStatus::Active.as_str()),
                sessions::hostname.eq("test-host"),
                sessions::launcher_id.eq(launcher_id),
                sessions::agent_type.eq("claude"),
                sessions::paused.eq(false),
            ))
            .execute(&mut conn)
            .expect("insert session");

        let running = load_desired_sessions(&mut conn, owner.id, launcher_id).expect("query");

        // Exactly the write `stop_session` performs.
        diesel::update(sessions::table.find(session_id))
            .set((
                sessions::paused.eq(true),
                sessions::status.eq(shared::SessionStatus::Disconnected.as_str()),
            ))
            .execute(&mut conn)
            .expect("stop write");

        let stopped = load_desired_sessions(&mut conn, owner.id, launcher_id).expect("query");

        let _ = diesel::delete(sessions::table.find(session_id)).execute(&mut conn);
        let _ = diesel::delete(crate::schema::users::table.find(owner.id)).execute(&mut conn);

        assert!(
            running.iter().any(|s| s.id == session_id),
            "a live session should be desired, or this test proves nothing"
        );
        assert!(
            !stopped.iter().any(|s| s.id == session_id),
            "a stopped session must not be relaunched by reconcile"
        );
    }

    use super::{
        crashloop_give_up, exit_is_launch_failure, launch_backoff, launcher_token_needs_refresh,
        recent_refresh_cutoff, token_grace_expires_at, LAUNCH_CRASHLOOP_GIVEUP,
    };

    #[test]
    fn backoff_is_zero_until_first_failure() {
        // Never-failed sessions (count 0, or a defensive negative) get no
        // backoff so reconcile launches them immediately.
        assert_eq!(launch_backoff(0).num_seconds(), 0);
        assert_eq!(launch_backoff(-3).num_seconds(), 0);
    }

    #[test]
    fn backoff_doubles_then_caps_at_15_minutes() {
        assert_eq!(launch_backoff(1).num_seconds(), 30);
        assert_eq!(launch_backoff(2).num_seconds(), 60);
        assert_eq!(launch_backoff(3).num_seconds(), 120);
        assert_eq!(launch_backoff(4).num_seconds(), 240);
        assert_eq!(launch_backoff(5).num_seconds(), 480);
        // 30 << 5 = 960, capped to the 900s (15min) ceiling.
        assert_eq!(launch_backoff(6).num_seconds(), 900);
    }

    #[test]
    fn backoff_saturates_without_overflow_for_large_counts() {
        // The shift is clamped, so even an absurd failure count stays at the
        // cap rather than overflowing the left-shift.
        assert_eq!(launch_backoff(1000).num_seconds(), 900);
        assert_eq!(launch_backoff(i32::MAX).num_seconds(), 900);
    }

    #[test]
    fn launch_failure_covers_all_fast_fail_exits() {
        use shared::SessionExitReason::*;
        // A bad-auth 401 can surface as any of these; all must accrue backoff.
        assert!(exit_is_launch_failure(CrashedEarly));
        assert!(exit_is_launch_failure(ResumeTargetMissing));
        assert!(exit_is_launch_failure(Error));
        assert!(exit_is_launch_failure(RegistrationRejected));
        // Healthy or intentional exits do not.
        assert!(!exit_is_launch_failure(Completed));
        assert!(!exit_is_launch_failure(Stopped));
    }

    #[test]
    fn crashloop_give_up_triggers_at_the_threshold() {
        assert!(!crashloop_give_up(0));
        assert!(!crashloop_give_up(LAUNCH_CRASHLOOP_GIVEUP - 1));
        assert!(crashloop_give_up(LAUNCH_CRASHLOOP_GIVEUP));
        assert!(crashloop_give_up(LAUNCH_CRASHLOOP_GIVEUP + 5));
    }

    #[test]
    fn launcher_token_refreshes_legacy_non_expiring_tokens() {
        let created = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let now = created + chrono::Duration::days(1);

        assert!(launcher_token_needs_refresh(created, None, now));
    }

    #[test]
    fn launcher_token_refreshes_after_half_life() {
        let created = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let expires = created + chrono::Duration::days(30);

        assert!(!launcher_token_needs_refresh(
            created,
            Some(expires),
            created + chrono::Duration::days(14)
        ));
        assert!(launcher_token_needs_refresh(
            created,
            Some(expires),
            created + chrono::Duration::days(15)
        ));
    }

    #[test]
    fn launcher_token_refreshes_malformed_expiry() {
        let created = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();

        assert!(launcher_token_needs_refresh(
            created,
            Some(created),
            created + chrono::Duration::seconds(1)
        ));
    }

    #[test]
    fn token_refresh_ack_graces_old_token_for_ten_minutes() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();

        assert_eq!(
            token_grace_expires_at(now),
            now + chrono::Duration::minutes(10)
        );
    }

    #[test]
    fn token_refresh_cooldown_looks_back_one_hour() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();

        assert_eq!(recent_refresh_cutoff(now), now - chrono::Duration::hours(1));
    }

    /// `InjectInput` routes through the shared input pipeline.
    ///
    /// The scheduler path used to carry its own seq-bump/persist/send copy;
    /// sharing `SessionManager::enqueue_input` with the web-client and
    /// agent-messaging paths keeps the three on one definition. Pins the
    /// equivalence the routing relies on: `send_mode: None` persists the
    /// `Normal` default, and the live frame carries the sequence the row was
    /// persisted with.
    #[test]
    fn inject_input_uses_shared_enqueue_pipeline() {
        use crate::schema::{pending_inputs, sessions};
        use diesel::prelude::*;
        use shared::{LauncherToServer, ServerToProxy};
        use uuid::Uuid;

        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");

        let owner = crate::test_support::insert_user(&mut conn, "inject_pipeline");
        let launcher_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let session_key = session_id.to_string();
        diesel::insert_into(sessions::table)
            .values((
                sessions::id.eq(session_id),
                sessions::user_id.eq(owner.id),
                sessions::session_name.eq("inject-pipeline"),
                sessions::session_key.eq(session_key.clone()),
                sessions::working_directory.eq("/tmp"),
                sessions::status.eq(shared::SessionStatus::Active.as_str()),
                sessions::hostname.eq("test-host"),
                sessions::launcher_id.eq(launcher_id),
                sessions::agent_type.eq("claude"),
                sessions::paused.eq(false),
            ))
            .execute(&mut conn)
            .expect("insert session");

        let app_state = crate::test_support::test_app_state(pool);
        let (tx, mut rx) = crate::handlers::websocket::conn_channel::<ServerToProxy>(64);
        app_state.session_manager.register_session(
            session_key.as_str().into(),
            tx,
            tokio_util::sync::CancellationToken::new(),
        );

        super::handle_launcher_message(
            LauncherToServer::InjectInput {
                session_id,
                content: "scheduled nudge".to_string(),
                scheduled_run_id: None,
            },
            launcher_id,
            owner.id,
            0,
            None,
            None,
            &app_state,
        );

        // Live proxy got the sequenced frame for the injected content...
        let frame = rx.try_recv().expect("sequenced input delivered");
        let seq = match &frame {
            ServerToProxy::SequencedInput {
                seq,
                content,
                send_mode,
                automated,
                ..
            } => {
                assert!(*automated);
                assert_eq!(
                    content,
                    &serde_json::Value::String("scheduled nudge".to_string())
                );
                assert_eq!(*send_mode, None);
                *seq
            }
            other => panic!("expected SequencedInput, got {other:?}"),
        };

        // ...backed by the persisted row under the `Normal` default...
        let mut conn = app_state.db_pool.get().expect("conn");
        let row: crate::models::PendingInput = pending_inputs::table
            .filter(pending_inputs::session_id.eq(session_id))
            .first(&mut conn)
            .expect("pending row");
        assert_eq!(row.seq_num, seq);
        assert_eq!(row.send_mode, "normal");
        let persisted: shared::PortalMessage = serde_json::from_str(&row.content).unwrap();
        assert!(persisted.automated);
        assert_eq!(
            persisted.agent_facing_text().as_deref(),
            Some("scheduled nudge")
        );

        // ...with Scheduler attribution for the sender chip.
        assert_eq!(
            app_state.session_manager.peek_last_input_sender(session_id),
            Some((owner.id, "Scheduler".to_string()))
        );

        // Cleanup (reverse FK order).
        let _ =
            diesel::delete(pending_inputs::table.filter(pending_inputs::session_id.eq(session_id)))
                .execute(&mut conn);
        let _ = diesel::delete(sessions::table.find(session_id)).execute(&mut conn);
        let _ = diesel::delete(crate::schema::users::table.find(owner.id)).execute(&mut conn);
    }
}

#[cfg(test)]
mod owner_relay_tests {
    use super::*;
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

    fn frames(
        rx: &mut crate::handlers::websocket::ConnReceiver<ServerToClient>,
    ) -> Vec<ServerToClient> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// The owner's dashboard learns which session failed to launch even when
    /// the launcher doesn't name it, and why a session's agent exited. After a
    /// failed launch's status update its other current members learn only
    /// that it stopped; a removed member learns nothing. An exit tells members
    /// nothing here (the proxy disconnect does, once committed).
    #[test]
    fn owner_gets_why_members_get_a_bare_invalidation() {
        use crate::models::NewSessionMember;
        use crate::schema::session_members;
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "launch-relay-owner");
        let editor = insert_user(&mut conn, "launch-relay-editor");
        let viewer = insert_user(&mut conn, "launch-relay-viewer");
        let removed = insert_user(&mut conn, "launch-relay-removed");
        let session = insert_session(&mut conn, owner.id, "launch-relay");
        for (user, role) in [
            (owner.id, "owner"),
            (editor.id, "editor"),
            (viewer.id, "viewer"),
            (removed.id, "viewer"),
        ] {
            diesel::insert_into(session_members::table)
                .values(NewSessionMember {
                    session_id: session.id,
                    user_id: user,
                    role: role.into(),
                })
                .execute(&mut conn)
                .unwrap();
        }
        diesel::delete(
            session_members::table
                .filter(session_members::session_id.eq(session.id))
                .filter(session_members::user_id.eq(removed.id)),
        )
        .execute(&mut conn)
        .unwrap();
        let channel = |user: Uuid| {
            let (tx, rx) = super::super::conn_channel(16);
            state.session_manager.add_user_client(user, tx);
            rx
        };
        let (mut rx, mut editor_rx, mut viewer_rx, mut removed_rx) = (
            channel(owner.id),
            channel(editor.id),
            channel(viewer.id),
            channel(removed.id),
        );
        let bare = ServerToClient::SessionExited {
            session_id: session.id,
            exit_code: None,
            reason: None,
        };
        // A member's frames, as JSON, carry nothing about why.
        let assert_bare =
            |member: &mut crate::handlers::websocket::ConnReceiver<ServerToClient>| {
                let received = frames(member);
                assert_eq!(received.len(), 1, "{received:?}");
                let wire = serde_json::to_string(&received[0]).unwrap();
                assert_eq!(wire, serde_json::to_string(&bare).unwrap());
                assert!(
                    !wire.contains("secret") && !wire.contains("reason"),
                    "{wire}"
                );
            };

        let request_id = Uuid::new_v4();
        state
            .session_manager
            .register_launch_session(request_id, session.id);
        handle_launcher_message(
            LauncherToServer::LaunchSessionResult {
                durable: false,
                request_id,
                success: false,
                session_id: None,
                pid: None,
                error: Some("/home/alice/secret: does not exist".into()),
            },
            Uuid::new_v4(),
            owner.id,
            0,
            None,
            None,
            &state,
        );
        let owner_frames = frames(&mut rx);
        assert!(
            matches!(owner_frames.as_slice(), [ServerToClient::LaunchSessionResult {success: false, session_id: Some(id), error: Some(e), ..}] if *id == session.id && e.contains("secret")),
            "{owner_frames:?}"
        );
        assert_bare(&mut editor_rx);
        assert_bare(&mut viewer_rx);
        assert!(frames(&mut removed_rx).is_empty());

        handle_launcher_message(
            LauncherToServer::SessionExited {
                session_id: session.id,
                exit_code: Some(1),
                reason: shared::SessionExitReason::CrashedEarly,
                scheduled_run_id: None,
            },
            Uuid::new_v4(),
            owner.id,
            0,
            None,
            None,
            &state,
        );
        let owner_frames = frames(&mut rx);
        assert!(
            matches!(owner_frames.as_slice(), [ServerToClient::SessionExited {session_id, exit_code: Some(1), reason: Some(shared::SessionExitReason::CrashedEarly)}] if *session_id == session.id),
            "{owner_frames:?}"
        );
        // The launcher's exit report can beat the proxy's disconnect, so it
        // tells members nothing: they hear once the status is committed.
        assert!(frames(&mut editor_rx).is_empty());
        assert!(frames(&mut viewer_rx).is_empty());
        assert!(frames(&mut removed_rx).is_empty());
    }
}
