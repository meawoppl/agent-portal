//! Inbound message handling for connected launcher WebSockets.

use diesel::prelude::*;
use shared::{LauncherToServer, ServerToClient, ServerToLauncher};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::backoff::record_exit_for_backoff;
use super::reconcile::reconcile_desired_sessions;
use super::token_refresh::grace_old_launcher_token;
use crate::db::launch_receipts::{self, LauncherEpoch, Receipt};
use crate::handlers::websocket::{
    continuations, member_status, session_manager, EnqueueInput, LauncherRpcKind,
};
use crate::AppState;

fn discard_scheduled_session(
    mode: Option<shared::SessionMode>,
    outcome: shared::api::ScheduledRunOutcome,
) -> bool {
    mode == Some(shared::SessionMode::Fresh)
        && outcome == shared::api::ScheduledRunOutcome::Finished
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

    let run = session_manager::ScheduledInputRun {
        launcher: firing.launcher,
        generation: connection_gen,
        id: firing.run_id,
        continues,
        report_required,
    };
    let content = if report_required {
        format!(
            "{content}\n\n{}",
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

pub(super) fn handle_launcher_message(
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
                        if let Err(e) =
                            crate::handlers::session_spawn::launch_failed(&mut conn, session_id)
                        {
                            warn!(
                                "{}: launch failure: {}",
                                crate::markers::SPAWN_LIFECYCLE_FAILED,
                                e
                            );
                        }
                        match crate::db::session_lifecycle::record_launch_failure(
                            &mut conn, session_id,
                        ) {
                            Err(e) => {
                                warn!("Failed to record launch failure for {}: {}", session_id, e);
                            }
                            Ok(outcome) if outcome.updated => {
                                member_status::notify_members_not_running(
                                    &app_state.session_manager,
                                    &mut conn,
                                    session_id,
                                    Some(user_id),
                                );
                                if let Some(session_name) = outcome.dropped_active_session_name {
                                    app_state.notifications.emit(
                                        crate::push::NotificationEvent::SessionDisconnected {
                                            session_id,
                                            session_name,
                                        },
                                    );
                                }
                            }
                            Ok(_) => {}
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
                LauncherRpcKind::Directory,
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
                LauncherRpcKind::Agent,
                request_id,
                msg,
            );
        }
        LauncherToServer::AgentLoginStartResult { request_id, .. }
        | LauncherToServer::AgentLoginOutcomeResult { request_id, .. }
        | LauncherToServer::InstallAgentResult { request_id, .. } => {
            // Same request/response correlation as the probe path.
            app_state.session_manager.complete_launcher_request(
                LauncherRpcKind::Agent,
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
                                continuations::mark_continuation_dropped(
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
                                continuations::mark_continuation_dropped(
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
                    Some(session_manager::ScheduledInputRun {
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
                continuations::ContinuationInput {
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
            continuations::mark_continuation_fired(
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
            continuations::mark_continuation_dropped(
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

            if let Err(e) = crate::handlers::helpers::delete_session_with_data(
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
