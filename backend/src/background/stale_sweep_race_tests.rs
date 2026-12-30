use super::{reconcile_live_candidates, sweep_stale_active_sessions};
use crate::db::session_lifecycle::{self, lock_proxy_lifecycle};
use crate::handlers::proxy_tokens::{issue_proxy_token, TokenPersist};
use crate::handlers::websocket::registration::{register_or_update_session, RegistrationParams};
use crate::schema::{sessions, users};
use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};
use diesel::prelude::*;
use shared::SessionStatus;
use std::sync::{Arc, Barrier};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn status_of(pool: &crate::db::DbPool, id: uuid::Uuid) -> String {
    let mut conn = pool.get().expect("conn");
    sessions::table
        .find(id)
        .select(sessions::status)
        .first::<String>(&mut conn)
        .expect("read status")
}

/// Regression test for the stale-session sweep vs concurrent proxy
/// registration race.
///
/// Before `sweep_stale_active_sessions` coordinated via `lock_proxy_lifecycle`,
/// the startup sweep snapshotted `SessionManager`, rechecked it, and ran
/// `UPDATE sessions SET status = 'disconnected' WHERE status = 'active'`.
/// Because a concurrent re-registration also writes `status = 'active'`, the
/// `Active` predicate alone could not distinguish a stale pre-restart `Active`
/// row from a freshly re-registered live session, demoting a live proxy back
/// to `Disconnected` and emitting a spurious `SessionDisconnected` push.
#[test]
fn stale_sweep_vs_concurrent_registration_never_strands_live_session() {
    let Some(pool) = shared_pool() else {
        return;
    };
    let state = Arc::new(test_app_state(pool.clone()));
    let (owner_id, session_a, session_b, replaced, token_a, token_b) = {
        let mut conn = pool.get().expect("conn");
        let owner = insert_user(&mut conn, "sweep-register-race");
        let session_a = insert_session(&mut conn, owner.id, "race-reg-wins");
        let session_b = insert_session(&mut conn, owner.id, "race-sweep-wins");
        let replaced = insert_session(&mut conn, owner.id, "race-replaced");
        session_lifecycle::mark_replaced(&mut conn, replaced.id).unwrap();
        let token_a = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            owner.id,
            TokenPersist::Create {
                name: "sweep-race-a",
            },
            Some(1),
        )
        .unwrap()
        .token;
        let token_b = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            owner.id,
            TokenPersist::Create {
                name: "sweep-race-b",
            },
            Some(1),
        )
        .unwrap()
        .token;
        (owner.id, session_a, session_b, replaced, token_a, token_b)
    };

    // --- Interleaving A: Registration acquires the lifecycle stripe first ---
    // Sweep already snapshotted `[session_a.id, replaced.id]` while `session_a`
    // was absent from `SessionManager`, and blocks on `lock_proxy_lifecycle`
    // while registration writes `Active` and registers the live socket.
    let reg_holding = Arc::new(Barrier::new(2));
    let sweep_pool = pool.clone();
    let sweep_manager = state.session_manager.clone();
    let sweep_barrier = reg_holding.clone();
    let candidates_a = vec![session_a.id, replaced.id];
    let sweep_handle = std::thread::spawn(move || {
        sweep_barrier.wait();
        sweep_stale_active_sessions(&sweep_pool, &sweep_manager, &candidates_a)
    });

    {
        let _lifecycle = lock_proxy_lifecycle(&session_a.id);
        reg_holding.wait();
        // Give the sweep thread time to reach and block on `lock_proxy_lifecycle`.
        std::thread::sleep(Duration::from_millis(25));

        let res = register_or_update_session(
            &state,
            &RegistrationParams {
                claude_session_id: session_a.id,
                session_name: &session_a.session_name,
                auth_token: Some(&token_a),
                working_directory: &session_a.working_directory,
                resuming: true,
                git_branch: &session_a.git_branch,
                client_version: &session_a.client_version,
                replaces_session_id: None,
                hostname: &session_a.hostname,
                launcher_id: session_a.launcher_id,
                agent_type: shared::AgentType::Claude,
                repo_url: &session_a.repo_url,
                scheduled_task_id: None,
                claude_args: &vec![],
            },
        );
        assert!(res.success, "concurrent registration must succeed");
        let (tx, _rx) = crate::handlers::websocket::conn_channel(8);
        state
            .session_manager
            .register_session(session_a.id.into(), tx, CancellationToken::new());
    }

    let dropped_a = sweep_handle.join().expect("sweep thread");
    assert!(
        dropped_a.is_empty(),
        "sweep must not demote concurrently registered session or Replaced row: {dropped_a:?}"
    );
    assert_eq!(
        status_of(&pool, session_a.id),
        SessionStatus::Active.as_str()
    );
    assert!(state.session_manager.is_proxy_connected(&session_a.id));
    assert_eq!(
        status_of(&pool, replaced.id),
        SessionStatus::Replaced.as_str()
    );

    // --- Interleaving B: Sweep acquires the lifecycle stripe first ---
    // Sweep transitions `session_b` from `Active -> Disconnected` under the
    // stripe lock while registration waits on the same stripe; registration
    // then unblocks, transitions `Disconnected -> Active`, and registers the
    // live socket so the session is never stranded in `Disconnected`.
    let sweep_holding = Arc::new(Barrier::new(2));
    let reg_state = state.clone();
    let reg_barrier = sweep_holding.clone();
    let session_b_clone = session_b.clone();
    let reg_handle = std::thread::spawn(move || {
        reg_barrier.wait();
        let _lifecycle = lock_proxy_lifecycle(&session_b_clone.id);
        let res = register_or_update_session(
            &reg_state,
            &RegistrationParams {
                claude_session_id: session_b_clone.id,
                session_name: &session_b_clone.session_name,
                auth_token: Some(&token_b),
                working_directory: &session_b_clone.working_directory,
                resuming: true,
                git_branch: &session_b_clone.git_branch,
                client_version: &session_b_clone.client_version,
                replaces_session_id: None,
                hostname: &session_b_clone.hostname,
                launcher_id: session_b_clone.launcher_id,
                agent_type: shared::AgentType::Claude,
                repo_url: &session_b_clone.repo_url,
                scheduled_task_id: None,
                claude_args: &vec![],
            },
        );
        assert!(res.success, "registration after sweep must succeed");
        let (tx, _rx) = crate::handlers::websocket::conn_channel(8);
        reg_state.session_manager.register_session(
            session_b_clone.id.into(),
            tx,
            CancellationToken::new(),
        );
    });

    let dropped_b = {
        let _lifecycle = lock_proxy_lifecycle(&session_b.id);
        sweep_holding.wait();
        // Give the registration thread time to block on `lock_proxy_lifecycle`.
        std::thread::sleep(Duration::from_millis(25));
        assert!(!state.session_manager.is_proxy_connected(&session_b.id));
        let mut conn = pool.get().expect("conn");
        session_lifecycle::disconnect_if_active(&mut conn, session_b.id).unwrap()
    };
    reg_handle.join().expect("registration thread");

    assert_eq!(dropped_b.as_deref(), Some(session_b.session_name.as_str()));
    assert_eq!(
        status_of(&pool, session_b.id),
        SessionStatus::Active.as_str()
    );
    assert!(state.session_manager.is_proxy_connected(&session_b.id));

    let mut conn = pool.get().expect("conn");
    let _ = diesel::delete(sessions::table.filter(sessions::id.eq_any([
        session_a.id,
        session_b.id,
        replaced.id,
    ])))
    .execute(&mut conn);
    let _ = diesel::delete(users::table.find(owner_id)).execute(&mut conn);
}

/// Symmetric race test: periodic live-session reconciliation must not promote
/// a session whose proxy disconnected concurrently after the live snapshot.
#[test]
fn reconcile_live_candidates_does_not_promote_concurrently_disconnected_session() {
    let Some(pool) = shared_pool() else {
        return;
    };
    let state = Arc::new(test_app_state(pool.clone()));
    let (owner_id, session) = {
        let mut conn = pool.get().expect("conn");
        let owner = insert_user(&mut conn, "reconcile-disconnect-race");
        let session = insert_session(&mut conn, owner.id, "race-reconcile");
        (owner.id, session)
    };

    let (tx, _rx) = crate::handlers::websocket::conn_channel(8);
    let gen =
        state
            .session_manager
            .register_session(session.id.into(), tx, CancellationToken::new());
    let live_snapshot = state.session_manager.registered_session_keys();
    assert!(live_snapshot.contains(&session.id));

    let disconnect_holding = Arc::new(Barrier::new(2));
    let reconcile_pool = pool.clone();
    let reconcile_manager = state.session_manager.clone();
    let reconcile_barrier = disconnect_holding.clone();
    let reconcile_handle = std::thread::spawn(move || {
        reconcile_barrier.wait();
        reconcile_live_candidates(&reconcile_pool, &reconcile_manager, &live_snapshot)
    });

    {
        let _lifecycle = lock_proxy_lifecycle(&session.id);
        disconnect_holding.wait();
        std::thread::sleep(Duration::from_millis(25));
        let mut conn = pool.get().expect("conn");
        assert_eq!(
            session_lifecycle::disconnect_if_active(&mut conn, session.id)
                .unwrap()
                .as_deref(),
            Some(session.session_name.as_str())
        );
        state
            .session_manager
            .unregister_session(&session.id, Some(gen));
    }

    let promoted = reconcile_handle.join().expect("reconcile thread");
    assert_eq!(
        promoted, 0,
        "reconcile must not re-promote a session that disconnected while waiting on the stripe"
    );
    assert_eq!(
        status_of(&pool, session.id),
        SessionStatus::Disconnected.as_str()
    );
    assert!(!state.session_manager.is_proxy_connected(&session.id));

    let mut conn = pool.get().expect("conn");
    let _ = diesel::delete(sessions::table.find(session.id)).execute(&mut conn);
    let _ = diesel::delete(users::table.find(owner_id)).execute(&mut conn);
}
