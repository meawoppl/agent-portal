//! Crash-loop backoff and auto-pause tracking for launcher-managed sessions.

use tracing::warn;
use uuid::Uuid;

/// Consecutive failed launches after which reconcile gives up and auto-pauses
/// the session instead of relaunching it forever. With the exponential backoff
/// below this is reached after the delay has already stretched to the 15-min
/// cap, so a genuinely-transient flap has had ample chance to recover first.
pub(super) const LAUNCH_CRASHLOOP_GIVEUP: i32 = 10;

/// How long a reconcile launch lease is held before it self-expires. Covers the
/// window between sending `LaunchSession` and the proxy registering (or the
/// launch failing). Long enough to outlast a normal spawn+register, short enough
/// that a launcher dying mid-launch frees the session for retry promptly.
pub(super) const LAUNCH_LEASE_SECS: i64 = 60;

/// Whether an exit reason counts as a *launch failure* that should accrue
/// backoff (and, past [`LAUNCH_CRASHLOOP_GIVEUP`], auto-pause). `Completed`
/// resets; `Stopped` is a clean intentional exit. Everything else is a failure
/// — crucially including `Error` / `RegistrationRejected`, which a bad-auth 401
/// often surfaces as and which previously accrued nothing, letting a
/// permanently-unauthed session relaunch forever.
pub(super) fn exit_is_launch_failure(reason: shared::SessionExitReason) -> bool {
    use shared::SessionExitReason::*;
    matches!(
        reason,
        CrashedEarly | ResumeTargetMissing | Error | RegistrationRejected
    )
}

/// Whether a session with this many consecutive failed launches should be
/// given up on (auto-paused) rather than retried again. Pure for unit testing.
pub(super) fn crashloop_give_up(failure_count: i32) -> bool {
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
pub(super) fn record_exit_for_backoff(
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

/// Exponential backoff between relaunch attempts for a session that keeps
/// failing to launch: 30s, 1m, 2m, … capped at 15 minutes. `failure_count`
/// is the number of consecutive failures so far (0 means "never failed", so
/// no backoff). See #1045.
pub(super) fn launch_backoff(failure_count: i32) -> chrono::Duration {
    if failure_count <= 0 {
        return chrono::Duration::zero();
    }
    // Cap the shift so `30 << n` can't overflow, then cap the result at 15min.
    let shift = (failure_count - 1).min(5) as u32;
    let secs = (30u64 << shift).min(900);
    chrono::Duration::seconds(secs as i64)
}
