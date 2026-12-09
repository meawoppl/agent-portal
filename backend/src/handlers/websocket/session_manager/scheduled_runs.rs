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
                .contains(&(self.first_input + i64::from(self.turns)))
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
        let mut run = self
            .scheduled_runs
            .entry(session_id)
            .or_insert_with(|| ActiveRun {
                launcher,
                id,
                first_input: seq,
                started: BTreeSet::new(),
                turns: 0,
                last_error: false,
                closing: false,
            });
        if run.id != id {
            *run = ActiveRun {
                launcher,
                id,
                first_input: seq,
                started: BTreeSet::new(),
                turns: 0,
                last_error: false,
                closing: false,
            };
        }
    }

    pub(crate) fn remove_scheduled_run(&self, session_id: Uuid, launcher: Uuid) {
        self.scheduled_runs
            .remove_if(&session_id, |_, run| run.launcher == launcher);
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
            if !self.send_to_launcher(
                &launcher,
                shared::ServerToLauncher::EndScheduledRun {
                    session_id,
                    run_id,
                    is_error,
                    turns,
                },
            ) {
                if let Some(mut run) = self.scheduled_runs.get_mut(&session_id) {
                    if run.id == run_id {
                        run.closing = false;
                    }
                }
            }
        }
    }
}
