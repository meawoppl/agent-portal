//! Close shared scheduled runs from committed turn evidence or their hard deadline.
use crate::scheduled_runs::{record_completed, turn_evidence, CompletedRun};
use diesel::{
    prelude::*,
    sql_types::{Bool, Integer, Timestamp, Uuid as SqlUuid},
};
use shared::api::ScheduledRunOutcome;
use uuid::Uuid;

#[derive(QueryableByName)]
struct ActiveRun {
    #[diesel(sql_type=SqlUuid)]
    session_id: Uuid,
    #[diesel(sql_type=SqlUuid)]
    user_id: Uuid,
    #[diesel(sql_type=SqlUuid)]
    task_id: Uuid,
    #[diesel(sql_type=SqlUuid)]
    run_id: Uuid,
    #[diesel(sql_type=Timestamp)]
    started_at: chrono::NaiveDateTime,
    #[diesel(sql_type=Integer)]
    max_runtime_minutes: i32,
    #[diesel(sql_type=Bool)]
    pending_input: bool,
}

const ACTIVE: &str =
    "SELECT r.id AS run_id,r.user_id,r.task_id,r.session_id,r.started_at,t.max_runtime_minutes,
 EXISTS(SELECT 1 FROM pending_inputs p WHERE p.session_id=r.session_id) AS pending_input
 FROM shared_host_sessions w JOIN scheduled_task_runs r ON w.session_id=r.session_id
 JOIN scheduled_tasks t ON t.id=r.task_id WHERE r.ended_at IS NULL";

impl ActiveRun {
    fn duration(&self) -> u64 {
        (chrono::Utc::now().naive_utc() - self.started_at)
            .num_seconds()
            .max(0) as u64
    }
    fn close(
        &self,
        conn: &mut PgConnection,
        outcome: ScheduledRunOutcome,
        exit_code: Option<i32>,
    ) -> QueryResult<()> {
        record_completed(
            conn,
            &CompletedRun {
                user_id: self.user_id,
                task_id: self.task_id,
                session_id: self.session_id,
                run_id: Some(self.run_id),
                exit_code,
                duration_secs: self.duration(),
                outcome: Some(outcome),
                turns: None,
                max_runtime_minutes: self.max_runtime_minutes,
            },
        )?;
        Ok(())
    }
}

pub(super) fn finish_session(
    conn: &mut PgConnection,
    session: Uuid,
    outcome: ScheduledRunOutcome,
    exit: Option<i32>,
) -> QueryResult<()> {
    if let Some(r) = diesel::sql_query(format!("{ACTIVE} AND w.session_id=$1"))
        .bind::<SqlUuid, _>(session)
        .get_result::<ActiveRun>(conn)
        .optional()?
    {
        r.close(conn, outcome, exit)?;
    }
    Ok(())
}

pub(super) fn reconcile(
    conn: &mut PgConnection,
    host: Uuid,
    manager: &crate::handlers::websocket::SessionManager,
) -> QueryResult<Vec<(Uuid, u64)>> {
    let mut stopped = Vec::new();
    let active = diesel::sql_query(format!(
        "{ACTIVE} AND w.host_id=$1 AND w.desired_running FOR UPDATE OF w"
    ))
    .bind::<SqlUuid, _>(host)
    .load::<ActiveRun>(conn)?;
    for r in active {
        let max = u64::try_from(r.max_runtime_minutes).unwrap_or(0) * 60;
        let outcome = if max > 0 && r.duration() >= max {
            ScheduledRunOutcome::TimedOut
        } else {
            let evidence = turn_evidence(conn, r.session_id, r.started_at)?;
            if evidence.turns == 0 || evidence.in_flight || r.pending_input {
                continue;
            }
            if evidence.last_is_error {
                ScheduledRunOutcome::Errored
            } else {
                ScheduledRunOutcome::Finished
            }
        };
        if let Some(generation) = manager.current_connection_gen(&r.session_id) {
            stopped.push((r.session_id, generation));
        }
        r.close(conn, outcome, None)?;
        crate::db::session_lifecycle::pause(conn, r.session_id)?;
    }
    Ok(stopped)
}
