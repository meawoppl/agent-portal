//! Desired-session reconciliation for connected launchers.

use shared::{ServerToLauncher, SessionStatus};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::backoff::{launch_backoff, LAUNCH_LEASE_SECS};
use crate::AppState;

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
        .filter(diesel::dsl::not(diesel::dsl::exists(
            crate::schema::shared_host_sessions::table
                .filter(crate::schema::shared_host_sessions::session_id.eq(sessions::id)),
        )))
        .filter(sessions::launcher_id.eq(launcher_id))
        .filter(sessions::paused.eq(false))
        .filter(sessions::scheduled_task_id.is_null())
        .filter(sessions::status.ne(SessionStatus::Replaced.as_str()))
        .select(Session::as_select())
        .load(conn)
}

pub(super) fn reconcile_desired_sessions(app_state: &AppState, launcher_id: Uuid, user_id: Uuid) {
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
pub(super) fn reconcile_resume_flag(pending_fork: bool, input_seq: i64) -> bool {
    !pending_fork && input_seq > 0
}
