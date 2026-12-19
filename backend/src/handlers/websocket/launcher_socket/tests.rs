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
    let _ = diesel::delete(pending_inputs::table.filter(pending_inputs::session_id.eq(session_id)))
        .execute(&mut conn);
    let _ = diesel::delete(sessions::table.find(session_id)).execute(&mut conn);
    let _ = diesel::delete(crate::schema::users::table.find(owner.id)).execute(&mut conn);
}
