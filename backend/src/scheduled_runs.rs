//! Durable record of each scheduled-task run.
//!
//! Fresh-mode runs delete their session on completion, so without this table a
//! run leaves nothing behind but cost totals. A row is opened when the launcher
//! reports `ScheduledRunStarted` and closed on `ScheduledRunCompleted`, with the
//! outcome classified *before* the session (and its `turn_metrics` link) goes.
//!
//! A row's id is the launcher's run id when it sends one, so a completion can
//! name exactly the run it ends; a replayed completion for a closed run is a
//! no-op. At most one run per `(task_id, session_id)` is open at a time, so a
//! launcher re-sending `ScheduledRunStarted` for an overlapping firing keeps
//! the open row rather than starting a second one.

use chrono::{DateTime, NaiveDateTime, Utc};
use diesel::prelude::*;
use shared::api::ScheduledRunOutcome;
use uuid::Uuid;

use crate::schema::{scheduled_task_runs, scheduled_tasks, sessions, turn_metrics};

/// What the session's turn metrics show about a run.
#[derive(Debug, Default, PartialEq)]
pub struct TurnEvidence {
    pub turns: i32,
    /// A turn started and never completed.
    pub in_flight: bool,
    pub last_turn_at: Option<NaiveDateTime>,
    pub last_is_error: bool,
    pub last_stop_reason: Option<String>,
}

type TurnRow = (DateTime<Utc>, Option<DateTime<Utc>>, bool, Option<String>);

impl TurnEvidence {
    /// Summarise turns ordered by start time.
    fn from_turns(rows: &[TurnRow]) -> Self {
        let completed: Vec<&TurnRow> = rows.iter().filter(|r| r.1.is_some()).collect();
        let last = completed.last();
        TurnEvidence {
            turns: completed.len() as i32,
            in_flight: rows.iter().any(|r| r.1.is_none()),
            last_turn_at: last.and_then(|r| r.1).map(|t| t.naive_utc()),
            last_is_error: last.is_some_and(|r| r.2),
            last_stop_reason: last.and_then(|r| r.3.clone()),
        }
    }
}

/// Load the evidence for turns that started at or after `since`.
pub fn turn_evidence(
    conn: &mut PgConnection,
    session_id: Uuid,
    since: NaiveDateTime,
) -> QueryResult<TurnEvidence> {
    let rows = turn_metrics::table
        .filter(turn_metrics::session_id.eq(session_id))
        .filter(turn_metrics::started_at.ge(since.and_utc()))
        .order(turn_metrics::started_at.asc())
        .select((
            turn_metrics::started_at,
            turn_metrics::completed_at,
            turn_metrics::is_error,
            turn_metrics::stop_reason,
        ))
        .load::<TurnRow>(conn)?;
    Ok(TurnEvidence::from_turns(&rows))
}

/// Classify a run the launcher reported no outcome for, claiming only what
/// the evidence proves. An idle session reaching its cap looks the same as
/// one whose metrics were never recorded, so that stays `Unknown`.
pub fn derive_outcome(
    evidence: &TurnEvidence,
    duration_secs: u64,
    max_runtime_minutes: i32,
) -> ScheduledRunOutcome {
    let cap_secs = u64::try_from(max_runtime_minutes).unwrap_or(0) * 60;
    if evidence.in_flight && cap_secs > 0 && duration_secs >= cap_secs {
        ScheduledRunOutcome::TimedOut
    } else if evidence.last_is_error {
        ScheduledRunOutcome::Errored
    } else {
        ScheduledRunOutcome::Unknown
    }
}

/// Open a run. `run_id` is the launcher's id for it, when it sends one.
///
/// A different launcher id while a run is still open on the same session
/// means the previous run never reported completion (its launcher died and a
/// continue-mode firing reused the session). That run is closed as `Unknown`
/// so the new one can open; re-sending the same id changes nothing.
pub fn record_started(
    conn: &mut PgConnection,
    user_id: Uuid,
    task_id: Uuid,
    session_id: Uuid,
    run_id: Option<Uuid>,
    report_required: bool,
) -> QueryResult<()> {
    conn.transaction(|conn| {
        if let Some(run_id) = run_id {
            sessions::table
                .find(session_id)
                .select(sessions::id)
                .for_update()
                .first::<Uuid>(conn)?;
            let already_recorded =
                diesel::select(diesel::dsl::exists(scheduled_task_runs::table.find(run_id)))
                    .get_result::<bool>(conn)?;
            if already_recorded {
                return Ok(());
            }
            diesel::update(
                scheduled_task_runs::table
                    .filter(scheduled_task_runs::task_id.eq(task_id))
                    .filter(scheduled_task_runs::session_id.eq(session_id))
                    .filter(scheduled_task_runs::ended_at.is_null())
                    .filter(scheduled_task_runs::id.ne(run_id)),
            )
            .set((
                scheduled_task_runs::ended_at.eq(diesel::dsl::now),
                scheduled_task_runs::outcome.eq(ScheduledRunOutcome::Unknown.as_str()),
            ))
            .execute(conn)?;
        }
        let inserted = diesel::insert_into(scheduled_task_runs::table)
            .values((
                scheduled_task_runs::id.eq(run_id.unwrap_or_else(Uuid::new_v4)),
                scheduled_task_runs::task_id.eq(task_id),
                scheduled_task_runs::user_id.eq(user_id),
                scheduled_task_runs::session_id.eq(session_id),
                scheduled_task_runs::report_required.eq(report_required),
            ))
            .on_conflict_do_nothing()
            .execute(conn)?;
        if inserted == 1 {
            diesel::update(scheduled_tasks::table.find(task_id))
                .filter(scheduled_tasks::user_id.eq(user_id))
                .set((
                    scheduled_tasks::last_run_at.eq(diesel::dsl::now),
                    scheduled_tasks::last_session_id.eq(session_id),
                ))
                .execute(conn)?;
        }
        Ok(())
    })
}

/// A single task firing. Overlapping firings may share a process and run ID.
#[derive(Clone, Copy)]
pub(crate) struct ScheduledInputOperation {
    pub id: Uuid,
    pub run_id: Uuid,
    pub launcher: Uuid,
    pub user: Uuid,
    pub session: Uuid,
}

impl ScheduledInputOperation {
    pub(crate) fn receipt(self, conn: &mut PgConnection) -> QueryResult<Option<i64>> {
        use crate::schema::scheduled_input_receipts as r;
        r::table
            .find(self.id)
            .filter(r::run_id.eq(self.run_id))
            .filter(r::user_id.eq(self.user))
            .filter(r::launcher_id.eq(self.launcher))
            .filter(r::session_id.eq(self.session))
            .select(r::input_seq)
            .first(conn)
            .optional()
    }

    pub(crate) fn lock_open_run(self, conn: &mut PgConnection) -> QueryResult<bool> {
        Ok(scheduled_task_runs::table
            .find(self.run_id)
            .filter(scheduled_task_runs::session_id.eq(self.session))
            .filter(scheduled_task_runs::user_id.eq(self.user))
            .filter(scheduled_task_runs::ended_at.is_null())
            .select(scheduled_task_runs::id)
            .for_update()
            .first::<Uuid>(conn)
            .optional()?
            .is_some())
    }

    pub(crate) fn commit(self, conn: &mut PgConnection, seq: i64) -> QueryResult<bool> {
        use crate::schema::scheduled_input_receipts as r;
        Ok(diesel::insert_into(r::table)
            .values((
                r::id.eq(self.id),
                r::run_id.eq(self.run_id),
                r::user_id.eq(self.user),
                r::launcher_id.eq(self.launcher),
                r::session_id.eq(self.session),
                r::input_seq.eq(seq),
            ))
            .on_conflict_do_nothing()
            .execute(conn)?
            == 1)
    }
}

/// A stored run, as the runs list reads it.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = scheduled_task_runs)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct RunRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub started_at: NaiveDateTime,
    pub ended_at: Option<NaiveDateTime>,
    pub duration_secs: Option<i64>,
    pub exit_code: Option<i32>,
    pub outcome: Option<String>,
    pub turns: Option<i32>,
    pub reported_success: Option<bool>,
    pub report_summary: Option<String>,
}

/// A task's most recent runs, newest first.
pub fn recent_runs(
    conn: &mut PgConnection,
    user_id: Uuid,
    task_id: Uuid,
    limit: i64,
) -> QueryResult<Vec<RunRecord>> {
    scheduled_task_runs::table
        .filter(scheduled_task_runs::user_id.eq(user_id))
        .filter(scheduled_task_runs::task_id.eq(task_id))
        .order(scheduled_task_runs::started_at.desc())
        .limit(limit)
        .select(RunRecord::as_select())
        .load(conn)
}

/// The run currently open on a session, if any.
pub fn open_run_id(
    conn: &mut PgConnection,
    user_id: Uuid,
    session_id: Uuid,
) -> QueryResult<Option<Uuid>> {
    scheduled_task_runs::table
        .filter(scheduled_task_runs::user_id.eq(user_id))
        .filter(scheduled_task_runs::session_id.eq(session_id))
        .filter(scheduled_task_runs::ended_at.is_null())
        .order(scheduled_task_runs::started_at.desc())
        .select(scheduled_task_runs::id)
        .first(conn)
        .optional()
}

/// A `ScheduledRunCompleted` report, already authorized against its session.
pub struct CompletedRun {
    pub user_id: Uuid,
    pub task_id: Uuid,
    pub session_id: Uuid,
    pub run_id: Option<Uuid>,
    pub exit_code: Option<i32>,
    pub duration_secs: u64,
    pub outcome: Option<ScheduledRunOutcome>,
    pub turns: Option<u32>,
    pub max_runtime_minutes: i32,
}

/// Longest run duration a report can claim. Bounds the start time inferred
/// for a run whose start report was lost; no run lives anywhere near this.
const MAX_REPORTED_DURATION_SECS: u64 = 30 * 24 * 60 * 60;

/// Close the run a completion names and return its outcome, or `None` when
/// there is no open run to close (a replay, or a run that was never opened
/// and that the report can't identify).
pub fn record_completed(
    conn: &mut PgConnection,
    run: &CompletedRun,
) -> QueryResult<Option<ScheduledRunOutcome>> {
    conn.transaction(|conn| close_run(conn, run))
}

fn close_run(
    conn: &mut PgConnection,
    run: &CompletedRun,
) -> QueryResult<Option<ScheduledRunOutcome>> {
    let now = Utc::now().naive_utc();
    let duration_secs = run.duration_secs.min(MAX_REPORTED_DURATION_SECS);
    let mut open = scheduled_task_runs::table
        .filter(scheduled_task_runs::user_id.eq(run.user_id))
        .filter(scheduled_task_runs::task_id.eq(run.task_id))
        .filter(scheduled_task_runs::session_id.eq(run.session_id))
        .filter(scheduled_task_runs::ended_at.is_null())
        .into_boxed();
    if let Some(id) = run.run_id {
        open = open.filter(scheduled_task_runs::id.eq(id));
    }
    let open = open
        .select((scheduled_task_runs::id, scheduled_task_runs::started_at))
        .first::<(Uuid, NaiveDateTime)>(conn)
        .optional()?;

    let (id, started_at) = match (open, run.run_id) {
        (Some(row), _) => row,
        // The start report was lost; the launcher's id still names the run.
        (None, Some(id)) => {
            let started_at = now - chrono::Duration::seconds(duration_secs as i64);
            let inserted = diesel::insert_into(scheduled_task_runs::table)
                .values((
                    scheduled_task_runs::id.eq(id),
                    scheduled_task_runs::task_id.eq(run.task_id),
                    scheduled_task_runs::user_id.eq(run.user_id),
                    scheduled_task_runs::session_id.eq(run.session_id),
                    scheduled_task_runs::started_at.eq(started_at),
                ))
                .on_conflict_do_nothing()
                .execute(conn)?;
            if inserted == 0 {
                return Ok(None);
            }
            (id, started_at)
        }
        (None, None) => return Ok(None),
    };

    let evidence = turn_evidence(conn, run.session_id, started_at)?;
    let outcome = run
        .outcome
        .unwrap_or_else(|| derive_outcome(&evidence, duration_secs, run.max_runtime_minutes));
    let (required, report) = scheduled_task_runs::table
        .find(id)
        .select((
            scheduled_task_runs::report_required,
            scheduled_task_runs::reported_success,
        ))
        .for_update()
        .first(conn)?;
    let outcome = match (outcome, required, report) {
        (ScheduledRunOutcome::Finished, _, Some(false)) => ScheduledRunOutcome::Errored,
        (ScheduledRunOutcome::Finished, true, None) => ScheduledRunOutcome::MissingReport,
        _ => outcome,
    };
    let turns = run
        .turns
        .map(|t| i32::try_from(t).unwrap_or(i32::MAX))
        .unwrap_or(evidence.turns);

    let closed = diesel::update(
        scheduled_task_runs::table
            .filter(scheduled_task_runs::id.eq(id))
            .filter(scheduled_task_runs::ended_at.is_null()),
    )
    .set((
        scheduled_task_runs::ended_at.eq(now),
        scheduled_task_runs::duration_secs.eq(duration_secs as i64),
        scheduled_task_runs::exit_code.eq(run.exit_code),
        scheduled_task_runs::outcome.eq(outcome.as_str()),
        scheduled_task_runs::turns.eq(turns),
        scheduled_task_runs::last_turn_at.eq(evidence.last_turn_at),
        scheduled_task_runs::stop_reason.eq(&evidence.last_stop_reason),
    ))
    .execute(conn)?;
    Ok((closed > 0).then_some(outcome))
}

pub(crate) fn report_state(conn: &mut PgConnection, id: Uuid) -> QueryResult<(bool, Option<bool>)> {
    scheduled_task_runs::table
        .find(id)
        .select((
            scheduled_task_runs::report_required,
            scheduled_task_runs::reported_success,
        ))
        .first(conn)
}

/// The first receipt wins. Repeating the same receipt is idempotent.
pub(crate) fn record_report(
    conn: &mut PgConnection,
    session_id: Uuid,
    id: Uuid,
    status: shared::api::ScheduledReportStatus,
    summary: Option<&str>,
) -> Result<bool, crate::errors::AppError> {
    use crate::secrets::redaction::{lock_generation, snapshot_for_user};
    use shared::api::SCHEDULED_REPORT_SUMMARY_BYTES as LIMIT;

    let success = matches!(status, shared::api::ScheduledReportStatus::Success);
    let run = scheduled_task_runs::table
        .find(id)
        .filter(scheduled_task_runs::session_id.eq(session_id))
        .filter(scheduled_task_runs::report_required)
        .filter(scheduled_task_runs::ended_at.is_null());
    conn.transaction(|conn| {
        let Some((owner, reported)) = run
            .select((
                scheduled_task_runs::user_id,
                scheduled_task_runs::reported_success,
            ))
            .first::<(Uuid, Option<bool>)>(conn)
            .optional()?
        else {
            return Ok(false);
        };
        if let Some(reported) = reported {
            return Ok(reported == success);
        }
        let summary = match summary.map(str::trim).filter(|text| !text.is_empty()) {
            Some(text) => {
                lock_generation(conn)?;
                let rules = snapshot_for_user(conn, owner)?;
                // Postgres text cannot represent NUL, including a JSON-escaped
                // NUL in a valid assistant reply or CLI report.
                let mut text = rules.redact_str(text).replace('\0', "\u{fffd}");
                text.truncate(text.floor_char_boundary(LIMIT));
                Some(text)
            }
            None => None,
        };
        let written = diesel::update(run.filter(scheduled_task_runs::reported_success.is_null()))
            .set((
                scheduled_task_runs::reported_success.eq(success),
                scheduled_task_runs::report_summary.eq(summary),
            ))
            .execute(conn)?;
        if written == 1 {
            return Ok(true);
        }
        // A concurrent identical receipt may have arrived while sanitizing.
        Ok(run
            .select(scheduled_task_runs::reported_success)
            .first::<Option<bool>>(conn)
            .optional()?
            .flatten()
            == Some(success))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    fn turn(start: i64, end: Option<i64>, is_error: bool) -> TurnRow {
        (at(start), end.map(at), is_error, Some("end_turn".into()))
    }

    #[test]
    fn no_turns_is_empty_evidence() {
        assert_eq!(TurnEvidence::from_turns(&[]), TurnEvidence::default());
    }

    #[test]
    fn evidence_counts_completed_turns_and_flags_one_in_flight() {
        let e = TurnEvidence::from_turns(&[
            turn(0, Some(10), false),
            turn(20, Some(30), false),
            turn(40, None, false),
        ]);
        assert_eq!(e.turns, 2);
        assert!(e.in_flight);
        assert_eq!(e.last_turn_at, Some(at(30).naive_utc()));
        assert_eq!(e.last_stop_reason.as_deref(), Some("end_turn"));
    }

    #[test]
    fn a_turn_still_running_at_the_cap_timed_out() {
        let e = TurnEvidence::from_turns(&[turn(0, None, false)]);
        assert_eq!(derive_outcome(&e, 1800, 30), ScheduledRunOutcome::TimedOut);
    }

    #[test]
    fn a_turn_running_before_the_cap_is_not_a_timeout() {
        let e = TurnEvidence::from_turns(&[turn(0, None, false)]);
        assert_eq!(derive_outcome(&e, 60, 30), ScheduledRunOutcome::Unknown);
    }

    #[test]
    fn a_failed_last_turn_errored() {
        let e = TurnEvidence::from_turns(&[turn(0, Some(5), false), turn(6, Some(9), true)]);
        assert_eq!(derive_outcome(&e, 1800, 30), ScheduledRunOutcome::Errored);
    }

    /// The #2632 symptom: the agent finished, then the session idled to the
    /// cap. Nothing proves why it ended, so the backend doesn't guess.
    #[test]
    fn a_completed_run_idling_to_the_cap_is_unknown() {
        let e = TurnEvidence::from_turns(&[turn(0, Some(40), false)]);
        assert_eq!(derive_outcome(&e, 1800, 30), ScheduledRunOutcome::Unknown);
    }

    mod db {
        use super::super::*;
        use crate::test_support::{insert_session, insert_user, shared_pool};

        fn task(conn: &mut PgConnection, user_id: Uuid) -> Uuid {
            use crate::schema::scheduled_tasks as t;
            diesel::insert_into(t::table)
                .values((
                    t::user_id.eq(user_id),
                    t::name.eq("nightly"),
                    t::cron_expression.eq("0 0 * * *"),
                    t::hostname.eq("host"),
                    t::working_directory.eq("/tmp"),
                    t::prompt.eq("check"),
                ))
                .returning(t::id)
                .get_result(conn)
                .unwrap()
        }

        fn completion(user_id: Uuid, task_id: Uuid, session_id: Uuid) -> CompletedRun {
            CompletedRun {
                user_id,
                task_id,
                session_id,
                run_id: None,
                exit_code: Some(0),
                duration_secs: 42,
                outcome: Some(ScheduledRunOutcome::Finished),
                turns: Some(1),
                max_runtime_minutes: 30,
            }
        }

        fn outcomes(conn: &mut PgConnection, task_id: Uuid) -> Vec<Option<String>> {
            scheduled_task_runs::table
                .filter(scheduled_task_runs::task_id.eq(task_id))
                .order(scheduled_task_runs::started_at.asc())
                .select(scheduled_task_runs::outcome)
                .load(conn)
                .unwrap()
        }

        #[test]
        fn overlap_resend_keeps_one_open_run_and_completion_closes_it_once() {
            let Some(pool) = shared_pool() else { return };
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "runs");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");

            record_started(&mut conn, user.id, task_id, session.id, None, false).unwrap();
            record_started(&mut conn, user.id, task_id, session.id, None, false).unwrap();
            assert_eq!(outcomes(&mut conn, task_id), vec![None]);
            assert!(open_run_id(&mut conn, user.id, session.id)
                .unwrap()
                .is_some());

            let done = completion(user.id, task_id, session.id);
            assert_eq!(
                record_completed(&mut conn, &done).unwrap(),
                Some(ScheduledRunOutcome::Finished)
            );
            assert_eq!(record_completed(&mut conn, &done).unwrap(), None);
            assert_eq!(outcomes(&mut conn, task_id), vec![Some("finished".into())]);
            assert_eq!(open_run_id(&mut conn, user.id, session.id).unwrap(), None);
        }

        #[test]
        fn a_run_id_names_the_run_and_survives_a_lost_start() {
            let Some(pool) = shared_pool() else { return };
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "runs");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");
            let run_id = Uuid::new_v4();

            let mut done = completion(user.id, task_id, session.id);
            done.run_id = Some(run_id);
            done.outcome = None;
            assert_eq!(
                record_completed(&mut conn, &done).unwrap(),
                Some(ScheduledRunOutcome::Unknown)
            );
            assert_eq!(record_completed(&mut conn, &done).unwrap(), None);

            let stored: Uuid = scheduled_task_runs::table
                .filter(scheduled_task_runs::task_id.eq(task_id))
                .select(scheduled_task_runs::id)
                .first(&mut conn)
                .unwrap();
            assert_eq!(stored, run_id);
        }

        #[test]
        fn a_completion_naming_another_run_leaves_the_open_one_alone() {
            let Some(pool) = shared_pool() else { return };
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "runs");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");
            let open = Uuid::new_v4();
            record_started(&mut conn, user.id, task_id, session.id, Some(open), false).unwrap();

            let mut stale = completion(user.id, task_id, session.id);
            stale.run_id = Some(open);
            record_completed(&mut conn, &stale).unwrap();
            record_started(
                &mut conn,
                user.id,
                task_id,
                session.id,
                Some(Uuid::new_v4()),
                false,
            )
            .unwrap();

            // A replay of the first run's completion must not close the second.
            assert_eq!(record_completed(&mut conn, &stale).unwrap(), None);
            assert!(open_run_id(&mut conn, user.id, session.id)
                .unwrap()
                .is_some());
        }

        /// A launcher died mid-run, and the next continue-mode firing reuses
        /// the session under a new run id.
        #[test]
        fn a_new_run_id_closes_the_orphaned_open_run() {
            let Some(pool) = shared_pool() else { return };
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "runs");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");
            let (orphan, next) = (Uuid::new_v4(), Uuid::new_v4());

            record_started(&mut conn, user.id, task_id, session.id, Some(orphan), false).unwrap();
            record_started(&mut conn, user.id, task_id, session.id, Some(next), false).unwrap();
            record_started(&mut conn, user.id, task_id, session.id, Some(next), false).unwrap();
            // A late duplicate start for the old run cannot close the next.
            record_started(&mut conn, user.id, task_id, session.id, Some(orphan), false).unwrap();
            assert_eq!(
                open_run_id(&mut conn, user.id, session.id).unwrap(),
                Some(next)
            );
            assert_eq!(
                outcomes(&mut conn, task_id),
                vec![Some("unknown".into()), None]
            );

            let mut done = completion(user.id, task_id, session.id);
            done.run_id = Some(next);
            assert_eq!(
                record_completed(&mut conn, &done).unwrap(),
                Some(ScheduledRunOutcome::Finished)
            );
        }

        #[test]
        fn required_report_is_first_write_wins_and_missing_report_is_not_success() {
            use shared::api::ScheduledReportStatus::{Failure, Success};
            let Some(pool) = shared_pool() else { return };
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "required_report");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");
            let mut done = completion(user.id, task_id, session.id);
            let run_id = Uuid::new_v4();
            done.run_id = Some(run_id);
            record_started(&mut conn, user.id, task_id, session.id, Some(run_id), true).unwrap();
            assert!(!record_report(&mut conn, Uuid::new_v4(), run_id, Success, None).unwrap());
            assert!(record_report(
                &mut conn,
                session.id,
                run_id,
                Failure,
                Some("Could not verify the release.")
            )
            .unwrap());
            assert!(record_report(
                &mut conn,
                session.id,
                run_id,
                Failure,
                Some("This repeat must not overwrite the first summary.")
            )
            .unwrap());
            assert!(!record_report(&mut conn, session.id, run_id, Success, None).unwrap());
            assert_eq!(
                scheduled_task_runs::table
                    .find(run_id)
                    .select(scheduled_task_runs::report_summary)
                    .first::<Option<String>>(&mut conn)
                    .unwrap()
                    .as_deref(),
                Some("Could not verify the release.")
            );
            assert_eq!(
                record_completed(&mut conn, &done).unwrap(),
                Some(ScheduledRunOutcome::Errored)
            );

            let next = Uuid::new_v4();
            done.run_id = Some(next);
            record_started(&mut conn, user.id, task_id, session.id, Some(next), true).unwrap();
            assert_eq!(
                record_completed(&mut conn, &done).unwrap(),
                Some(ScheduledRunOutcome::MissingReport)
            );
            assert!(!record_report(&mut conn, session.id, next, Success, None).unwrap());
            let failed = Uuid::new_v4();
            done.run_id = Some(failed);
            done.outcome = Some(ScheduledRunOutcome::Errored);
            record_started(&mut conn, user.id, task_id, session.id, Some(failed), true).unwrap();
            assert_eq!(
                record_completed(&mut conn, &done).unwrap(),
                Some(ScheduledRunOutcome::Errored)
            );
        }

        #[tokio::test]
        async fn cli_report_requires_the_calling_sessions_bound_token() {
            use crate::handlers::proxy_tokens::{
                issue_proxy_token, link_token_to_session, TokenPersist, LAUNCH_TOKEN_NAME,
            };
            use axum::{
                extract::{Path, State},
                http::{HeaderMap, StatusCode},
                Json,
            };
            use shared::api::{ScheduledReportRequest, ScheduledReportStatus};
            use std::sync::Arc;

            let Some(pool) = shared_pool() else { return };
            let app = Arc::new(crate::test_support::test_app_state(pool.clone()));
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "report_auth");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");
            let other = insert_session(&mut conn, user.id, "other");
            let run_id = Uuid::new_v4();
            record_started(&mut conn, user.id, task_id, session.id, Some(run_id), true).unwrap();
            let issue = |conn: &mut PgConnection, bound_session| {
                let token = issue_proxy_token(
                    conn,
                    app.jwt_secret.as_bytes(),
                    user.id,
                    TokenPersist::Create {
                        name: LAUNCH_TOKEN_NAME,
                    },
                    None,
                )
                .unwrap()
                .token;
                link_token_to_session(conn, &token, bound_session);
                let mut headers = HeaderMap::new();
                headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
                headers
            };
            let wrong = issue(&mut conn, other.id);
            let right = issue(&mut conn, session.id);
            drop(conn);
            let request = || {
                Json(ScheduledReportRequest {
                    run_id,
                    status: ScheduledReportStatus::Success,
                    summary: None,
                })
            };
            use crate::handlers::agent_comms::post_scheduled_report;
            assert!(matches!(
                post_scheduled_report(State(app.clone()), Path(session.id), wrong, request()).await,
                Err(crate::errors::AppError::Forbidden)
            ));
            assert_eq!(
                post_scheduled_report(State(app.clone()), Path(session.id), right, request())
                    .await
                    .unwrap(),
                StatusCode::NO_CONTENT
            );
            let mut conn = pool.get().unwrap();
            assert_eq!(report_state(&mut conn, run_id).unwrap(), (true, Some(true)));
        }

        #[test]
        fn an_absurd_reported_duration_is_clamped() {
            let Some(pool) = shared_pool() else { return };
            let mut conn = pool.get().unwrap();
            let user = insert_user(&mut conn, "runs");
            let task_id = task(&mut conn, user.id);
            let session = insert_session(&mut conn, user.id, "run");

            let mut done = completion(user.id, task_id, session.id);
            done.run_id = Some(Uuid::new_v4());
            done.duration_secs = u64::MAX;
            assert!(record_completed(&mut conn, &done).unwrap().is_some());
        }
    }
}
