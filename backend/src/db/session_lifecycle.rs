//! Durable session lifecycle and `sessions.status` transitions.
//!
//! All production writes to `sessions.status` (inserts and state transitions)
//! live in this module so terminal and reconnect invariants are enforced in one
//! place:
//! - [`SessionStatus::Replaced`] is strictly terminal — no lifecycle path
//!   (`pause`, `resume`, `activate_on_registration`, `disconnect_if_active`,
//!   `disconnect_stale_active`, `reconcile_live_disconnected`,
//!   `record_launch_failure`, `claim_launch_lease`) may resurrect or mutate a
//!   `Replaced` row.
//! - Creation commits the session, fork metadata and owner membership together.
//! - Tokens, websocket dispatch and queued input remain outside these
//!   transactions: they involve live state and retain their existing
//!   compensation paths.
use crate::models::{NewSessionMember, NewSessionWithId, Session};
use diesel::prelude::*;
use shared::{SessionRole, SessionStatus};
use uuid::Uuid;

/// Pure transition rules for `sessions.status`, mirrored by the SQL guards in
/// this module.
///
/// `Replaced` is strictly terminal. `Inactive` is a legacy status that is
/// never written as a target, though existing `Inactive` rows may still
/// transition to `Active`, `Disconnected`, or `Replaced`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn can_transition(from: SessionStatus, to: SessionStatus) -> bool {
    if from.is_terminal() {
        return false;
    }
    matches!(
        to,
        SessionStatus::Active | SessionStatus::Disconnected | SessionStatus::Replaced
    )
}

pub(crate) struct DesiredSessionDraft {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub working_directory: String,
    pub session_name: String,
    pub hostname: String,
    pub launcher_id: Option<Uuid>,
    pub client_version: Option<String>,
    pub launcher_version: Option<String>,
    pub agent_type: shared::AgentType,
    pub claude_args: Vec<String>,
    pub forked_from_session_id: Option<Uuid>,
    pub fork_point_turn_id: Option<String>,
    pub fork_create_worktree: bool,
}

pub(crate) struct ActiveSessionDraft<'a> {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub session_name: &'a str,
    pub working_directory: &'a str,
    pub git_branch: Option<&'a str>,
    pub client_version: Option<&'a str>,
    pub hostname: &'a str,
    pub launcher_id: Option<Uuid>,
    pub agent_type: shared::AgentType,
    pub repo_url: Option<&'a str>,
    pub scheduled_task_id: Option<Uuid>,
    pub claude_args: &'a [String],
    pub launcher_version: Option<String>,
}

pub(crate) struct RegistrationReattach<'a> {
    pub allow_paused_override: bool,
    pub working_directory: &'a str,
    pub git_branch: Option<&'a str>,
    pub client_version: Option<&'a str>,
    pub hostname: &'a str,
    pub repo_url: Option<&'a str>,
    pub launcher_id: Option<Uuid>,
    pub claude_args: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchFailureOutcome {
    /// Whether the session row was updated (false when missing or `Replaced`).
    pub updated: bool,
    /// Populated with `session_name` only when this failure genuinely dropped
    /// an `Active` session to `Disconnected`.
    pub dropped_active_session_name: Option<String>,
}

pub(crate) fn create_desired_session(
    conn: &mut PgConnection,
    draft: DesiredSessionDraft,
) -> QueryResult<()> {
    conn.transaction(|conn| {
        use crate::schema::{session_members, sessions};
        use diesel::prelude::*;

        let new_session = NewSessionWithId {
            id: draft.session_id,
            user_id: draft.user_id,
            session_name: draft.session_name,
            session_key: draft.session_id.to_string(),
            working_directory: draft.working_directory,
            status: SessionStatus::Disconnected.as_str().to_string(),
            git_branch: None,
            client_version: draft.client_version,
            hostname: draft.hostname,
            launcher_id: draft.launcher_id,
            agent_type: draft.agent_type.as_str().to_string(),
            repo_url: None,
            scheduled_task_id: None,
            paused: false,
            claude_args: draft.claude_args.clone().into(),
            // Stamp the launcher's live version now — the registry entry that
            // holds it is gone by archive time (see
            // `NewSessionWithId::launcher_version`).
            launcher_version: draft.launcher_version,
        };

        diesel::insert_into(sessions::table)
            .values(&new_session)
            .execute(conn)?;

        if draft.forked_from_session_id.is_some() || draft.fork_point_turn_id.is_some() {
            diesel::update(sessions::table.find(draft.session_id))
                .set((
                    sessions::forked_from_session_id.eq(draft.forked_from_session_id),
                    sessions::fork_point_turn_id.eq(draft.fork_point_turn_id),
                    sessions::fork_launch_pending.eq(true),
                    sessions::fork_create_worktree.eq(draft.fork_create_worktree),
                ))
                .execute(conn)?;
        }

        diesel::insert_into(session_members::table)
            .values(NewSessionMember {
                session_id: draft.session_id,
                user_id: draft.user_id,
                role: SessionRole::Owner.as_str().to_string(),
            })
            .execute(conn)?;

        Ok(())
    })
}

/// Create a new `Active` session on first proxy registration together with its
/// owner membership row.
pub(crate) fn create_active_session(
    conn: &mut PgConnection,
    draft: ActiveSessionDraft<'_>,
) -> QueryResult<Session> {
    conn.transaction(|conn| {
        use crate::schema::{session_members, sessions};

        let new_session = NewSessionWithId {
            id: draft.session_id,
            user_id: draft.user_id,
            session_name: draft.session_name.to_string(),
            session_key: draft.session_id.to_string(),
            working_directory: draft.working_directory.to_string(),
            status: SessionStatus::Active.as_str().to_string(),
            git_branch: draft.git_branch.map(str::to_string),
            client_version: draft.client_version.map(str::to_string),
            hostname: draft.hostname.to_string(),
            launcher_id: draft.launcher_id,
            agent_type: draft.agent_type.as_str().to_string(),
            repo_url: draft.repo_url.map(str::to_string),
            scheduled_task_id: draft.scheduled_task_id,
            paused: false,
            claude_args: draft.claude_args.to_vec().into(),
            launcher_version: draft.launcher_version,
        };

        let session = diesel::insert_into(sessions::table)
            .values(&new_session)
            .get_result::<Session>(conn)?;

        diesel::insert_into(session_members::table)
            .values(NewSessionMember {
                session_id: session.id,
                user_id: draft.user_id,
                role: SessionRole::Owner.as_str().to_string(),
            })
            .execute(conn)?;

        Ok(session)
    })
}

/// Reactivate an existing session on proxy registration (`Active`, `paused = false`).
///
/// Refuses terminal `Replaced` rows unconditionally, and refuses `paused = true`
/// rows unless `reattach.allow_paused_override` is true (unbound proxy/user
/// attach). Returns `0` when the row is missing, replaced, or blocked by pause.
pub(crate) fn activate_on_registration(
    conn: &mut PgConnection,
    id: Uuid,
    reattach: &RegistrationReattach<'_>,
) -> QueryResult<usize> {
    use crate::schema::sessions;
    use diesel::IntoSql;

    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.ne(SessionStatus::Replaced.as_str()))
            .filter(
                sessions::paused.eq(false).or(reattach
                    .allow_paused_override
                    .into_sql::<diesel::sql_types::Bool>()),
            ),
    )
    .set((
        sessions::status.eq(SessionStatus::Active.as_str()),
        sessions::paused.eq(false),
        // Note: launch_failure_count is intentionally NOT reset here. A
        // crash-looping session registers successfully on every attempt
        // (then exits ~1s later), so resetting on registration kept the
        // backoff pinned at zero. The counter is reset only on a healthy
        // completed run (see `record_exit_for_backoff`), so it reflects
        // runtime health and crash-loop backoff can escalate.
        //
        // Release the launch lease: registration means this launch is no
        // longer in flight, so reconcile may claim it again once the
        // session stops running.
        sessions::launch_lease_until.eq(None::<chrono::NaiveDateTime>),
        sessions::last_activity.eq(diesel::dsl::now),
        sessions::updated_at.eq(diesel::dsl::now),
        sessions::working_directory.eq(reattach.working_directory),
        sessions::git_branch.eq(reattach.git_branch),
        sessions::client_version.eq(reattach.client_version),
        sessions::hostname.eq(reattach.hostname),
        sessions::repo_url.eq(reattach.repo_url),
        sessions::launcher_id.eq(reattach.launcher_id),
        sessions::fork_launch_pending.eq(false),
        sessions::claude_args.eq(crate::models::JsonVec(reattach.claude_args.to_vec())),
    ))
    .execute(conn)
}

/// Mark a superseded session as terminally `Replaced`.
///
/// Idempotent: returns `0` when the row does not exist or is already `Replaced`.
pub(crate) fn mark_replaced(conn: &mut PgConnection, id: Uuid) -> QueryResult<usize> {
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.ne(SessionStatus::Replaced.as_str())),
    )
    .set((
        sessions::status.eq(SessionStatus::Replaced.as_str()),
        sessions::updated_at.eq(diesel::dsl::now),
    ))
    .execute(conn)
}

/// Transition a single `Active` session to `Disconnected` on proxy teardown.
///
/// Returns `Some(session_name)` only when this call actually flipped
/// `Active -> Disconnected`. Already-`Disconnected` and terminal `Replaced`
/// rows are untouched and return `Ok(None)`.
pub(crate) fn disconnect_if_active(
    conn: &mut PgConnection,
    id: Uuid,
) -> QueryResult<Option<String>> {
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.eq(SessionStatus::Active.as_str())),
    )
    .set((
        sessions::status.eq(SessionStatus::Disconnected.as_str()),
        sessions::updated_at.eq(diesel::dsl::now),
    ))
    .returning(sessions::session_name)
    .get_result(conn)
    .optional()
}

/// Bulk-transition stale `Active` sessions to `Disconnected` after startup
/// reconnect grace elapses.
///
/// Returns `(id, session_name)` only for rows that actually transitioned
/// `Active -> Disconnected`, so callers never emit disconnect notifications
/// for rows that were already disconnected or replaced concurrently.
pub(crate) fn disconnect_stale_active(
    conn: &mut PgConnection,
    stale_ids: &[Uuid],
) -> QueryResult<Vec<(Uuid, String)>> {
    if stale_ids.is_empty() {
        return Ok(Vec::new());
    }
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .filter(sessions::id.eq_any(stale_ids))
            .filter(sessions::status.eq(SessionStatus::Active.as_str())),
    )
    .set((
        sessions::status.eq(SessionStatus::Disconnected.as_str()),
        sessions::updated_at.eq(diesel::dsl::now),
    ))
    .returning((sessions::id, sessions::session_name))
    .load(conn)
}

/// Promote demonstrably-live, unpaused sessions from `Disconnected` back to
/// `Active` during periodic status healing (#1605).
///
/// Promote-only and guarded against both `Replaced` (via `status = Disconnected`)
/// and `paused = true` (so a concurrent stop/pause cannot be overwritten back
/// to `Active` by a stale live snapshot).
pub(crate) fn reconcile_live_disconnected(
    conn: &mut PgConnection,
    live_ids: &[Uuid],
) -> QueryResult<usize> {
    if live_ids.is_empty() {
        return Ok(0);
    }
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .filter(sessions::status.eq(SessionStatus::Disconnected.as_str()))
            .filter(sessions::paused.eq(false))
            .filter(sessions::id.eq_any(live_ids)),
    )
    .set((
        sessions::status.eq(SessionStatus::Active.as_str()),
        sessions::updated_at.eq(diesel::dsl::now),
    ))
    .execute(conn)
}

/// Record a failed launch attempt without pausing the session (#1045).
///
/// Runs atomically under a row lock so concurrent replacement cannot be
/// resurrected back to `Disconnected` and disconnect notifications only fire
/// when a genuinely `Active` session drops.
pub(crate) fn record_launch_failure(
    conn: &mut PgConnection,
    id: Uuid,
) -> QueryResult<LaunchFailureOutcome> {
    conn.transaction(|conn| {
        use crate::schema::sessions;

        let prior: Option<(String, String)> = sessions::table
            .find(id)
            .for_update()
            .select((sessions::status, sessions::session_name))
            .first::<(String, String)>(conn)
            .optional()?;

        let Some((prior_status, session_name)) = prior else {
            return Ok(LaunchFailureOutcome {
                updated: false,
                dropped_active_session_name: None,
            });
        };

        if prior_status == SessionStatus::Replaced.as_str() {
            return Ok(LaunchFailureOutcome {
                updated: false,
                dropped_active_session_name: None,
            });
        }

        let updated = diesel::update(
            sessions::table
                .find(id)
                .filter(sessions::status.ne(SessionStatus::Replaced.as_str())),
        )
        .set((
            sessions::launch_failure_count.eq(sessions::launch_failure_count + 1),
            sessions::last_launch_attempt_at.eq(diesel::dsl::now),
            sessions::status.eq(SessionStatus::Disconnected.as_str()),
            // Release the launch lease so backoff (above) is the sole gate on
            // the next retry.
            sessions::launch_lease_until.eq(None::<chrono::NaiveDateTime>),
            sessions::updated_at.eq(diesel::dsl::now),
        ))
        .execute(conn)?;

        let dropped_active_session_name =
            (updated > 0 && prior_status == SessionStatus::Active.as_str()).then_some(session_name);

        Ok(LaunchFailureOutcome {
            updated: updated > 0,
            dropped_active_session_name,
        })
    })
}

/// Persist a pause/stop before dispatching any process action.
///
/// Refuses terminal `Replaced` rows so stopping a superseded session cannot
/// resurrect it as `Disconnected`.
pub(crate) fn pause(conn: &mut PgConnection, id: Uuid) -> QueryResult<usize> {
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.ne(SessionStatus::Replaced.as_str())),
    )
    .set((
        sessions::paused.eq(true),
        sessions::status.eq(SessionStatus::Disconnected.as_str()),
        sessions::updated_at.eq(diesel::dsl::now),
    ))
    .execute(conn)
}

/// Resume does not rewrite status, fork metadata or the launch lease.
///
/// Refuses terminal `Replaced` rows so a superseded session cannot be unpaused
/// and picked up by launch reconciliation.
pub(crate) fn resume(conn: &mut PgConnection, id: Uuid) -> QueryResult<usize> {
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.ne(SessionStatus::Replaced.as_str())),
    )
    .set((
        sessions::paused.eq(false),
        sessions::updated_at.eq(diesel::dsl::now),
    ))
    .execute(conn)
}

/// A failed resume dispatch restores only the desired pause bit.
pub(crate) fn cancel_resume(conn: &mut PgConnection, id: Uuid) -> QueryResult<usize> {
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.ne(SessionStatus::Replaced.as_str())),
    )
    .set(sessions::paused.eq(true))
    .execute(conn)
}

/// Claim with one conditional UPDATE so concurrent reconcilers cannot both win.
/// Equality is deliberately still held; only a strictly expired lease is free.
/// Terminal `Replaced` sessions can never acquire a launch lease.
pub(crate) fn claim_launch_lease(
    conn: &mut PgConnection,
    id: Uuid,
    now: chrono::NaiveDateTime,
    until: chrono::NaiveDateTime,
) -> QueryResult<usize> {
    use crate::schema::sessions;
    diesel::update(
        sessions::table
            .find(id)
            .filter(sessions::status.ne(SessionStatus::Replaced.as_str()))
            .filter(
                sessions::launch_lease_until
                    .is_null()
                    .or(sessions::launch_lease_until.lt(now)),
            ),
    )
    .set(sessions::launch_lease_until.eq(Some(until)))
    .execute(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Session;
    use crate::schema::{session_members, sessions};
    use crate::test_support::{insert_session, insert_user, shared_pool};

    fn draft(user_id: Uuid) -> DesiredSessionDraft {
        DesiredSessionDraft {
            session_id: Uuid::new_v4(),
            user_id,
            working_directory: "/repo/project".into(),
            session_name: "desired session".into(),
            hostname: "launcher-host".into(),
            launcher_id: Some(Uuid::new_v4()),
            client_version: Some("client-test".into()),
            launcher_version: Some("launcher-test".into()),
            agent_type: shared::AgentType::Codex,
            claude_args: vec!["-c".into(), "model=test".into()],
            forked_from_session_id: None,
            fork_point_turn_id: None,
            fork_create_worktree: false,
        }
    }

    fn reattach(allow_paused_override: bool) -> RegistrationReattach<'static> {
        RegistrationReattach {
            allow_paused_override,
            working_directory: "/repo/reattached",
            git_branch: Some("main"),
            client_version: Some("2.15.0"),
            hostname: "reattach-host",
            repo_url: Some("https://example.com/repo.git"),
            launcher_id: None,
            claude_args: &[],
        }
    }

    #[test]
    fn status_transition_matrix_enforces_replaced_finality_and_forbids_inactive_target() {
        let all = [
            SessionStatus::Active,
            SessionStatus::Inactive,
            SessionStatus::Disconnected,
            SessionStatus::Replaced,
        ];
        for from in all {
            assert_eq!(SessionStatus::parse(from.as_str()), Some(from));
            for to in all {
                let expected = !from.is_terminal() && to != SessionStatus::Inactive;
                assert_eq!(
                    can_transition(from, to),
                    expected,
                    "unexpected transition verdict for {from:?} -> {to:?}"
                );
            }
        }
        assert!(SessionStatus::Replaced.is_terminal());
        assert!(!SessionStatus::Active.is_terminal());
        assert!(!SessionStatus::Disconnected.is_terminal());
        assert!(!SessionStatus::Inactive.is_terminal());
        assert_eq!(SessionStatus::parse("unknown"), None);
    }

    /// Architectural guardrail: every production write to `sessions.status`
    /// must go through `backend/src/db/session_lifecycle.rs`.
    #[test]
    fn production_status_writes_are_centralized_in_session_lifecycle() {
        use std::path::{Path, PathBuf};

        fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read_dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    collect_rs(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }

        let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let canonical_owner = src_root.join("db").join("session_lifecycle.rs");
        let mut files = Vec::new();
        collect_rs(&src_root, &mut files);

        let mut violations = Vec::new();
        for path in files {
            if path == canonical_owner {
                continue;
            }
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if file_name == "tests.rs"
                || file_name.ends_with("_tests.rs")
                || file_name == "test_support.rs"
            {
                continue;
            }
            let contents = std::fs::read_to_string(&path).expect("read source");
            // Strip inline `#[cfg(test)]` modules at the bottom of production files.
            let prod = contents.split("\n#[cfg(test)]").next().unwrap_or(&contents);

            // Check for Diesel `.set(...)` blocks writing `sessions::status.eq(`.
            let mut offset = 0;
            while let Some(rel) = prod[offset..].find("sessions::status.eq(") {
                let abs = offset + rel;
                let prefix = &prod[..abs];
                let last_set = prefix.rfind(".set(");
                let last_filter = prefix.rfind(".filter(");
                if last_set > last_filter {
                    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
                    violations.push(format!(
                        "{}:{line} writes sessions::status directly",
                        path.display()
                    ));
                }
                offset = abs + "sessions::status.eq(".len();
            }

            // Check for raw SQL `UPDATE sessions` mutating `status`.
            let lower = prod.to_ascii_lowercase();
            let mut sql_offset = 0;
            while let Some(rel) = lower[sql_offset..].find("update sessions") {
                let abs = sql_offset + rel;
                let window_end = (abs + 400).min(lower.len());
                let snippet = &lower[abs..window_end];
                if snippet.contains("status =") || snippet.contains("status=") {
                    let line = lower[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
                    violations.push(format!(
                        "{}:{line} raw SQL updates sessions.status directly",
                        path.display()
                    ));
                }
                sql_offset = abs + "update sessions".len();
            }
        }

        assert!(
            violations.is_empty(),
            "Found direct production writes to sessions.status outside session_lifecycle.rs:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn creation_preserves_metadata_and_commits_owner_with_fork_settings() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let owner = insert_user(conn, "desired-metadata");
            let source = insert_session(conn, owner.id, "source");
            for fork in [false, true] {
                let mut draft = draft(owner.id);
                let id = draft.session_id;
                let launcher = draft.launcher_id;
                if fork {
                    draft.forked_from_session_id = Some(source.id);
                    draft.fork_point_turn_id = Some("turn-42".into());
                    draft.fork_create_worktree = true;
                }
                create_desired_session(conn, draft)?;
                let row = sessions::table.find(id).first::<Session>(conn)?;
                assert_eq!(row.id, id);
                assert_eq!(row.session_key, id.to_string());
                assert_eq!(row.user_id, owner.id);
                assert_eq!(row.launcher_id, launcher);
                assert_eq!(row.session_name, "desired session");
                assert_eq!(row.working_directory, "/repo/project");
                assert_eq!(row.hostname, "launcher-host");
                assert_eq!(row.client_version.as_deref(), Some("client-test"));
                assert_eq!(row.launcher_version.as_deref(), Some("launcher-test"));
                assert_eq!(row.agent_type, "codex");
                assert_eq!(row.claude_args.0, ["-c", "model=test"]);
                assert_eq!(row.status, SessionStatus::Disconnected.as_str());
                assert!(!row.paused);
                assert_eq!(row.forked_from_session_id, fork.then_some(source.id));
                assert_eq!(row.fork_point_turn_id.as_deref(), fork.then_some("turn-42"));
                assert_eq!(row.fork_launch_pending, fork);
                assert_eq!(row.fork_create_worktree, fork);
                assert!(row.launch_lease_until.is_none());
                let members = session_members::table
                    .filter(session_members::session_id.eq(id))
                    .select((session_members::user_id, session_members::role))
                    .load::<(Uuid, String)>(conn)?;
                assert_eq!(
                    members,
                    vec![(owner.id, SessionRole::Owner.as_str().into())]
                );
            }
            Ok(())
        });
    }

    #[test]
    fn membership_failure_rolls_back_session_and_fork_metadata() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let owner = insert_user(conn, "desired-rollback");
            let source = insert_session(conn, owner.id, "source");
            let mut draft = draft(owner.id);
            draft.forked_from_session_id = Some(source.id);
            draft.fork_point_turn_id = Some("turn-rollback".into());
            draft.fork_create_worktree = true;
            let id = draft.session_id;
            // This transaction-local trigger forces failure at the final write,
            // after both the session INSERT and fork UPDATE have succeeded.
            diesel::sql_query("CREATE FUNCTION pg_temp.reject_desired_owner() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected membership failure'; END $$").execute(conn)?;
            diesel::sql_query(format!("CREATE TRIGGER reject_desired_owner BEFORE INSERT ON session_members FOR EACH ROW WHEN (NEW.session_id = '{id}'::uuid) EXECUTE FUNCTION pg_temp.reject_desired_owner()" )).execute(conn)?;
            assert!(create_desired_session(conn, draft).is_err());
            assert_eq!(sessions::table.find(id).count().get_result::<i64>(conn)?, 0);
            assert_eq!(session_members::table.filter(session_members::session_id.eq(id)).count().get_result::<i64>(conn)?, 0);
            assert_eq!(sessions::table.find(source.id).count().get_result::<i64>(conn)?, 1);
            Ok(())
        });
    }

    #[test]
    fn pause_resume_and_lease_preserve_unrelated_session_state() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let owner = insert_user(conn, "desired-transitions");
            let mut draft = draft(owner.id);
            draft.fork_point_turn_id = Some("turn-kept".into());
            let id = draft.session_id;
            create_desired_session(conn, draft)?;
            let now =
                chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros())
                    .unwrap()
                    .naive_utc();
            let until = now + chrono::Duration::seconds(30);
            assert_eq!(claim_launch_lease(conn, id, now, until)?, 1);
            assert_eq!(claim_launch_lease(conn, id, now, until)?, 0);
            assert_eq!(claim_launch_lease(conn, id, until, until)?, 0);
            pause(conn, id)?;
            assert!(sessions::table
                .find(id)
                .select(sessions::paused)
                .first::<bool>(conn)?);
            resume(conn, id)?;
            let resumed = sessions::table.find(id).first::<Session>(conn)?;
            assert!(!resumed.paused);
            assert_eq!(resumed.status, SessionStatus::Disconnected.as_str());
            cancel_resume(conn, id)?;
            let row = sessions::table.find(id).first::<Session>(conn)?;
            assert!(row.paused);
            assert_eq!(row.updated_at, resumed.updated_at);
            assert_eq!(row.launch_lease_until, Some(until));
            assert_eq!(row.fork_point_turn_id.as_deref(), Some("turn-kept"));
            assert!(row.fork_launch_pending);
            let later = until + chrono::Duration::seconds(1);
            assert_eq!(
                claim_launch_lease(conn, id, later, later + chrono::Duration::seconds(30))?,
                1
            );
            Ok(())
        });
    }

    #[test]
    fn replaced_is_terminal_against_every_lifecycle_writer() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let owner = insert_user(conn, "replaced-terminal");
            let session = create_active_session(
                conn,
                ActiveSessionDraft {
                    session_id: Uuid::new_v4(),
                    user_id: owner.id,
                    session_name: "superseded",
                    working_directory: "/repo",
                    git_branch: Some("main"),
                    client_version: None,
                    hostname: "host",
                    launcher_id: None,
                    agent_type: shared::AgentType::Claude,
                    repo_url: None,
                    scheduled_task_id: None,
                    claude_args: &[],
                    launcher_version: None,
                },
            )?;
            let id = session.id;
            assert_eq!(session.status, SessionStatus::Active.as_str());

            // Mark replaced once (transitions); repeated mark_replaced is a no-op.
            assert_eq!(mark_replaced(conn, id)?, 1);
            assert_eq!(mark_replaced(conn, id)?, 0);

            // Every lifecycle writer must refuse to resurrect or mutate Replaced.
            assert_eq!(pause(conn, id)?, 0);
            assert_eq!(resume(conn, id)?, 0);
            assert_eq!(cancel_resume(conn, id)?, 0);
            assert_eq!(disconnect_if_active(conn, id)?, None);
            assert!(disconnect_stale_active(conn, &[id])?.is_empty());
            assert_eq!(reconcile_live_disconnected(conn, &[id])?, 0);
            assert_eq!(
                record_launch_failure(conn, id)?,
                LaunchFailureOutcome {
                    updated: false,
                    dropped_active_session_name: None,
                }
            );
            assert_eq!(activate_on_registration(conn, id, &reattach(false))?, 0);
            assert_eq!(activate_on_registration(conn, id, &reattach(true))?, 0);
            let now =
                chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros())
                    .unwrap()
                    .naive_utc();
            assert_eq!(
                claim_launch_lease(conn, id, now, now + chrono::Duration::seconds(30))?,
                0
            );

            let final_row = sessions::table.find(id).first::<Session>(conn)?;
            assert_eq!(final_row.status, SessionStatus::Replaced.as_str());
            assert!(!final_row.paused);
            assert_eq!(final_row.launch_failure_count, 0);
            assert!(final_row.launch_lease_until.is_none());
            Ok(())
        });
    }

    #[test]
    fn reconnect_pause_reconcile_stale_cleanup_and_launch_failure_semantics() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let owner = insert_user(conn, "reconnect-semantics");
            let session = create_active_session(
                conn,
                ActiveSessionDraft {
                    session_id: Uuid::new_v4(),
                    user_id: owner.id,
                    session_name: "live-session",
                    working_directory: "/repo",
                    git_branch: None,
                    client_version: None,
                    hostname: "host",
                    launcher_id: None,
                    agent_type: shared::AgentType::Claude,
                    repo_url: None,
                    scheduled_task_id: None,
                    claude_args: &[],
                    launcher_version: None,
                },
            )?;
            let id = session.id;

            // Active -> Disconnected via proxy disconnect returns session name once.
            assert_eq!(
                disconnect_if_active(conn, id)?.as_deref(),
                Some("live-session")
            );
            assert_eq!(disconnect_if_active(conn, id)?, None);

            // Periodic live reconcile promotes unpaused Disconnected -> Active.
            assert_eq!(reconcile_live_disconnected(conn, &[id])?, 1);
            assert_eq!(reconcile_live_disconnected(conn, &[id])?, 0);

            // Startup stale cleanup drops Active -> Disconnected and reports only transitioned rows.
            let stale_other = insert_session(conn, owner.id, "already-replaced");
            assert_eq!(mark_replaced(conn, stale_other.id)?, 1);
            let dropped = disconnect_stale_active(conn, &[id, stale_other.id])?;
            assert_eq!(dropped, vec![(id, "live-session".to_string())]);
            assert!(disconnect_stale_active(conn, &[id])?.is_empty());

            // Pause blocks both bound proxy reattach AND periodic live reconcile.
            assert_eq!(pause(conn, id)?, 1);
            assert_eq!(reconcile_live_disconnected(conn, &[id])?, 0);
            assert_eq!(activate_on_registration(conn, id, &reattach(false))?, 0);

            // Unbound reattach (explicit user/CLI attach) clears pause and activates.
            assert_eq!(activate_on_registration(conn, id, &reattach(true))?, 1);
            let active = sessions::table.find(id).first::<Session>(conn)?;
            assert_eq!(active.status, SessionStatus::Active.as_str());
            assert!(!active.paused);

            // Launch failure on Active reports dropped_active_session_name and increments counter.
            let active_fail = record_launch_failure(conn, id)?;
            assert_eq!(
                active_fail,
                LaunchFailureOutcome {
                    updated: true,
                    dropped_active_session_name: Some("live-session".to_string()),
                }
            );
            // Subsequent launch failure while already Disconnected updates counter without push.
            let disconnected_fail = record_launch_failure(conn, id)?;
            assert_eq!(
                disconnected_fail,
                LaunchFailureOutcome {
                    updated: true,
                    dropped_active_session_name: None,
                }
            );
            let after_failures = sessions::table.find(id).first::<Session>(conn)?;
            assert_eq!(after_failures.status, SessionStatus::Disconnected.as_str());
            assert_eq!(after_failures.launch_failure_count, 2);
            assert!(after_failures.launch_lease_until.is_none());
            Ok(())
        });
    }
}
