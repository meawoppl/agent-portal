//! Run-scoped completion fences. An input echo and its terminal output must
//! both commit before the hub asks the launcher to stop a scheduled process.
use super::SessionManager;
use crate::{
    db::DbPool,
    schema::{pending_inputs, sessions},
};
use diesel::prelude::*;
use std::collections::BTreeSet;
use uuid::Uuid;

pub(super) struct ActiveRun {
    launcher: Uuid,
    id: Uuid,
    first_input: i64,
    started: BTreeSet<i64>,
    turns: u32,
    last_error: bool,
    closing: bool,
}

impl ActiveRun {
    fn record(&mut self, input: Option<i64>, terminal: Option<bool>) {
        if self.closing {
            return;
        }
        if let Some(seq) = input.filter(|seq| *seq >= self.first_input) {
            self.started.insert(seq);
        }
        if let Some(error) = terminal {
            if self
                .started
                .remove(&(self.first_input + i64::from(self.turns)))
            {
                self.turns += 1;
                self.last_error = error;
            }
        }
    }

    fn drained(&self, latest_input: i64) -> bool {
        !self.closing
            && self.turns > 0
            && self.first_input + i64::from(self.turns) - 1 == latest_input
    }
}

impl SessionManager {
    pub(crate) fn track_scheduled_input(
        &self,
        session_id: Uuid,
        launcher: Uuid,
        id: Uuid,
        seq: i64,
    ) {
        let run = self.scheduled_runs.entry(session_id);
        let new_run = || ActiveRun {
            launcher,
            id,
            first_input: seq,
            started: BTreeSet::new(),
            turns: 0,
            last_error: false,
            closing: false,
        };
        let mut existing = run.or_insert_with(new_run);
        if existing.id != id {
            *existing = new_run();
        }
    }

    pub(crate) fn remove_scheduled_run(&self, session_id: Uuid, launcher: Uuid, id: Option<Uuid>) {
        if self
            .scheduled_runs
            .remove_if(&session_id, |_, run| {
                run.launcher == launcher && id.is_none_or(|id| id == run.id)
            })
            .is_some()
        {
            self.mark_turn_finished(session_id);
        }
    }

    pub(super) fn scheduled_run_is_closing(&self, session_id: Uuid) -> bool {
        self.scheduled_runs
            .get(&session_id)
            .is_some_and(|run| run.closing)
    }

    pub(crate) fn observe_scheduled_output(
        &self,
        session_id: Uuid,
        input: Option<i64>,
        terminal: Option<bool>,
        pool: &DbPool,
    ) {
        if let Some(mut run) = self.scheduled_runs.get_mut(&session_id) {
            run.record(input, terminal);
        }
        if terminal.is_some() {
            self.try_end_scheduled_run(session_id, pool);
        }
    }

    pub(crate) fn try_end_scheduled_run(&self, session_id: Uuid, pool: &DbPool) {
        // Ordinary sessions never enter this path. Obtain the same row lock
        // that serializes enqueue so a follow-up cannot slip past this check.
        if !self
            .scheduled_runs
            .get(&session_id)
            .is_some_and(|run| !run.closing && run.turns > 0)
        {
            return;
        }
        let Ok(mut conn) = pool.get() else { return };
        let decision = conn.transaction::<_, diesel::result::Error, _>(|conn| {
            let latest = sessions::table
                .find(session_id)
                .select(sessions::input_seq)
                .for_update()
                .first::<i64>(conn)?;
            let pending = diesel::select(diesel::dsl::exists(
                pending_inputs::table.filter(pending_inputs::session_id.eq(session_id)),
            ))
            .get_result::<bool>(conn)?;
            if pending {
                return Ok(None);
            }
            let Some(mut run) = self.scheduled_runs.get_mut(&session_id) else {
                return Ok(None);
            };
            if !run.drained(latest) {
                return Ok(None);
            }
            run.closing = true;
            Ok(Some((run.launcher, run.id, run.last_error, run.turns)))
        });
        if let Ok(Some((launcher, run_id, is_error, turns))) = decision {
            self.send_to_launcher(
                &launcher,
                shared::ServerToLauncher::EndScheduledRun {
                    session_id,
                    run_id,
                    is_error,
                    turns,
                },
            );
        }
    }

    /// A queued websocket send is not a delivery acknowledgement. Repeat a
    /// fenced stop on heartbeats until the process is no longer advertised.
    pub(crate) fn retry_scheduled_stops(&self, launcher: Uuid, running: &[Uuid], pool: &DbPool) {
        for &session_id in running {
            let state = self
                .scheduled_runs
                .get(&session_id)
                .filter(|run| run.launcher == launcher && run.turns > 0)
                .map(|run| (run.closing, run.id, run.last_error, run.turns));
            match state {
                Some((true, run_id, is_error, turns)) => {
                    self.send_to_launcher(
                        &launcher,
                        shared::ServerToLauncher::EndScheduledRun {
                            session_id,
                            run_id,
                            is_error,
                            turns,
                        },
                    );
                }
                Some((false, ..)) => self.try_end_scheduled_run(session_id, pool),
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_terminal_and_queued_follow_up_do_not_finish_the_run() {
        let manager = SessionManager::new();
        let session_id = Uuid::new_v4();
        manager.track_scheduled_input(session_id, Uuid::new_v4(), Uuid::new_v4(), 8);
        let mut run = manager.scheduled_runs.get_mut(&session_id).unwrap();

        run.record(Some(7), Some(false));
        assert!(!run.drained(8));
        run.record(Some(8), None);
        run.record(Some(9), None);
        run.record(None, Some(false));
        assert!(run.drained(8));
        assert!(!run.drained(9));
        run.record(None, Some(true));
        assert!(run.drained(9));
        assert_eq!(run.turns, 2);
        assert!(run.last_error);
    }
}
