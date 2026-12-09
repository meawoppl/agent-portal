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

#[derive(Clone, Copy)]
pub(crate) struct ScheduledInputRun {
    pub launcher: Uuid,
    pub generation: u64,
    pub id: Uuid,
    pub continues: bool,
    pub report_required: bool,
}

#[derive(Clone, Copy)]
enum ReportReminder {
    NotSent,
    Enqueuing,
    Sent(i64),
}

pub(super) struct ActiveRun {
    identity: ScheduledInputRun,
    first_input: i64,
    started: BTreeSet<i64>,
    turns: u32,
    last_error: bool,
    closing: bool,
    reminder: ReportReminder,
}

impl ActiveRun {
    fn record(&mut self, input: Option<i64>, terminal: Option<bool>) {
        if self.closing {
            return;
        }
        if let Some(seq) = input.filter(|seq| *seq >= self.first_input) {
            self.started.insert(seq);
        }
        // Each terminal certifies at most one input. If a harness folds
        // several queued inputs into a turn, keep the cap as the fallback.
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
        identity: ScheduledInputRun,
        seq: i64,
    ) {
        let run = self.scheduled_runs.entry(session_id);
        let new_run = || ActiveRun {
            identity,
            first_input: seq,
            started: BTreeSet::new(),
            turns: 0,
            last_error: false,
            closing: false,
            reminder: ReportReminder::NotSent,
        };
        let mut existing = run.or_insert_with(new_run);
        if existing.identity.id != identity.id {
            *existing = new_run();
        }
    }

    pub(crate) fn remove_scheduled_run(&self, session_id: Uuid, launcher: Uuid, id: Option<Uuid>) {
        if self
            .scheduled_runs
            .remove_if(&session_id, |_, run| {
                run.identity.launcher == launcher && id.is_none_or(|id| id == run.identity.id)
            })
            .is_some()
        {
            self.mark_turn_finished(session_id);
        }
    }

    /// A launcher can restart before reporting completion. A newly launched
    /// continue run can reuse the session ID without inheriting its old fence.
    pub(super) fn replace_scheduled_run(&self, session_id: Uuid, launcher: Uuid, id: Uuid) {
        self.scheduled_runs.remove_if(&session_id, |_, run| {
            run.identity.launcher == launcher && run.identity.id != id
        });
    }

    pub(crate) fn observe_scheduled_exit(&self, session_id: Uuid, launcher: Uuid, id: Uuid) {
        self.drop_continue_fence(session_id, |run| run.launcher == launcher && run.id == id);
    }

    fn drop_continue_fence(
        &self,
        session_id: Uuid,
        matches: impl FnOnce(ScheduledInputRun) -> bool,
    ) {
        if self
            .scheduled_runs
            .remove_if(&session_id, |_, run| {
                run.closing && run.identity.continues && matches(run.identity)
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

    pub(crate) fn tracks_scheduled_run(&self, session_id: Uuid) -> bool {
        self.scheduled_runs.contains_key(&session_id)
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
        enum Decision {
            Remind(ScheduledInputRun),
            Stop(Uuid, Uuid, bool, u32),
        }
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
            if run.identity.report_required
                && !run.last_error
                && crate::scheduled_runs::report_state(conn, run.identity.id)?
                    .1
                    .is_none()
            {
                match run.reminder {
                    ReportReminder::NotSent => {
                        run.reminder = ReportReminder::Enqueuing;
                        return Ok(Some(Decision::Remind(run.identity)));
                    }
                    ReportReminder::Sent(seq) if latest >= seq => {}
                    ReportReminder::Enqueuing | ReportReminder::Sent(_) => return Ok(None),
                }
            }
            run.closing = true;
            Ok(Some(Decision::Stop(
                run.identity.launcher,
                run.identity.id,
                run.last_error,
                run.turns,
            )))
        });
        drop(conn);
        match decision {
            Ok(Some(Decision::Remind(run))) => {
                let prompt = format!(
                    "Portal has not received the required scheduled run outcome. Do not repeat the task. {}",
                    shared::api::scheduled_report_instructions(run.id)
                );
                let queued = self.enqueue_input_with_run(
                    pool,
                    &session_id.to_string(),
                    session_id,
                    super::EnqueueInput {
                        content: shared::PortalMessage::automated_prompt(prompt).to_json(),
                        send_mode: None,
                        reasoning_effort: None,
                        client_msg_id: None,
                    },
                    Some(run),
                );
                if let Some(mut current) = self.scheduled_runs.get_mut(&session_id) {
                    if current.identity.id == run.id {
                        current.reminder = if queued.durable {
                            ReportReminder::Sent(queued.seq)
                        } else {
                            ReportReminder::NotSent
                        };
                    }
                }
            }
            Ok(Some(Decision::Stop(launcher, run_id, is_error, turns))) => {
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
            _ => {}
        }
    }

    /// A queued websocket send is not a delivery acknowledgement. Repeat a
    /// fenced stop on heartbeats until the process is no longer advertised.
    pub(crate) fn retry_scheduled_stops(
        &self,
        launcher: Uuid,
        generation: u64,
        running: &[Uuid],
        pool: &DbPool,
    ) {
        let missing: Vec<_> = self
            .scheduled_runs
            .iter()
            .filter(|entry| {
                entry.identity.launcher == launcher
                    && entry.identity.generation <= generation
                    && entry.identity.continues
                    && entry.closing
                    && !running.contains(entry.key())
            })
            .map(|entry| (*entry.key(), entry.identity.id))
            .collect();
        for (session_id, run_id) in missing {
            self.drop_continue_fence(session_id, |run| {
                run.launcher == launcher && run.id == run_id && run.generation <= generation
            });
        }
        for &session_id in running {
            let state = self
                .scheduled_runs
                .get(&session_id)
                .filter(|run| {
                    run.identity.launcher == launcher
                        && run.identity.generation <= generation
                        && run.turns > 0
                })
                .map(|run| (run.closing, run.identity.id, run.last_error, run.turns));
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
        manager.track_scheduled_input(
            session_id,
            ScheduledInputRun {
                launcher: Uuid::new_v4(),
                generation: 0,
                id: Uuid::new_v4(),
                continues: true,
                report_required: false,
            },
            8,
        );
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

    #[test]
    fn scheduled_stop_waits_for_the_durable_queue_to_empty() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "scheduled_drain");
        let session = crate::test_support::insert_session(&mut conn, user.id, "scheduled drain");
        let manager = SessionManager::new();
        let launcher = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let (sender, mut receiver) = crate::handlers::websocket::conn_channel(4);
        manager
            .try_register_launcher(
                launcher,
                super::super::LauncherConnection {
                    log_span: tracing::Span::none(),
                    sender,
                    launcher_name: "scheduled drain test".into(),
                    hostname: "scheduled drain host".into(),
                    user_id: user.id,
                    running_sessions: vec![session.id],
                    working_directory: None,
                    version: "test".into(),
                    capabilities: vec![],
                    cancel: tokio_util::sync::CancellationToken::new(),
                    gen: 0,
                    last_seen: Default::default(),
                    system: None,
                },
            )
            .unwrap();

        diesel::update(sessions::table.find(session.id))
            .set(sessions::input_seq.eq(1_i64))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(pending_inputs::table)
            .values(crate::models::NewPendingInput {
                session_id: session.id,
                seq_num: 1,
                content: "scheduled prompt".into(),
                send_mode: "normal".into(),
                client_msg_id: None,
                reasoning_effort: None,
            })
            .execute(&mut conn)
            .unwrap();

        manager.track_scheduled_input(
            session.id,
            ScheduledInputRun {
                launcher,
                generation: 1,
                id: run_id,
                continues: true,
                report_required: false,
            },
            1,
        );
        manager.observe_scheduled_output(session.id, Some(1), None, &pool);
        manager.observe_scheduled_output(session.id, None, Some(false), &pool);
        assert!(receiver.try_recv().is_err());
        diesel::delete(pending_inputs::table.filter(pending_inputs::session_id.eq(session.id)))
            .execute(&mut conn)
            .unwrap();

        manager.try_end_scheduled_run(session.id, &pool);
        assert!(
            matches!(receiver.try_recv().unwrap(), shared::ServerToLauncher::EndScheduledRun {
            session_id, run_id: id, is_error: false, turns: 1,
        } if session_id == session.id && id == run_id)
        );
        assert!(manager.scheduled_run_is_closing(session.id));
        manager.remove_scheduled_run(session.id, launcher, Some(Uuid::new_v4()));
        assert!(manager.scheduled_run_is_closing(session.id));
        manager.replace_scheduled_run(session.id, launcher, run_id);
        assert!(manager.scheduled_run_is_closing(session.id));
        manager.observe_scheduled_exit(session.id, launcher, Uuid::new_v4());
        assert!(manager.scheduled_run_is_closing(session.id));
        manager.retry_scheduled_stops(launcher, 0, &[], &pool);
        assert!(manager.scheduled_run_is_closing(session.id));
        manager.retry_scheduled_stops(launcher, 1, &[], &pool);
        assert!(!manager.scheduled_run_is_closing(session.id));
        diesel::delete(crate::schema::users::table.find(user.id))
            .execute(&mut conn)
            .unwrap();
    }
}
