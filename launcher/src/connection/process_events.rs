//! Local lifecycle cleanup happens even if its report cannot reach the hub.
use super::supervisor::{Delivery, WorkIdentity};
use crate::process_manager::{ProcessManager, SessionExited};
use crate::scheduler::Scheduler;
use shared::{api::ScheduledRunOutcome, LauncherToServer, SessionExitReason};

pub(super) fn exited(
    process_manager: &mut ProcessManager,
    scheduler: &mut Scheduler,
    exited: SessionExited,
) -> Delivery {
    tracing::info!(session_id = %exited.session_id, exit_code = ?exited.exit_code, "Session exited");
    process_manager.remove_finished(&exited.session_id);
    let mut frames = vec![LauncherToServer::SessionExited {
        session_id: exited.session_id,
        exit_code: exited.exit_code,
        scheduled_run_id: scheduler.run_id(&exited.session_id),
        reason: exited.reason,
    }];
    if let Some(run) = scheduler.on_session_exited(&exited.session_id) {
        let outcome = classify_scheduled_exit(run.timed_out, run.terminal, exited.reason);
        frames.push(LauncherToServer::ScheduledRunCompleted {
            task_id: run.task_id,
            session_id: exited.session_id,
            exit_code: exited.exit_code,
            duration_secs: run.started_at.elapsed().as_secs(),
            run_id: Some(run.run_id),
            outcome: Some(outcome),
            turns: run.terminal.map(|(_, turns)| turns),
        });
    }
    Delivery {
        label: format!("session exit {}", exited.session_id),
        identity: WorkIdentity::Notification,
        frames,
    }
}

fn classify_scheduled_exit(
    timed_out: bool,
    terminal: Option<(bool, u32)>,
    reason: SessionExitReason,
) -> ScheduledRunOutcome {
    if timed_out {
        return ScheduledRunOutcome::TimedOut;
    }
    match terminal {
        Some((false, _)) => ScheduledRunOutcome::Finished,
        Some((true, _)) => ScheduledRunOutcome::Errored,
        None => match reason {
            SessionExitReason::Stopped => ScheduledRunOutcome::Cancelled,
            SessionExitReason::Error
            | SessionExitReason::RegistrationRejected
            | SessionExitReason::ResumeTargetMissing => ScheduledRunOutcome::Errored,
            SessionExitReason::Completed | SessionExitReason::CrashedEarly => {
                ScheduledRunOutcome::Crashed
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_process_exit_does_not_establish_turn_success() {
        assert_eq!(
            classify_scheduled_exit(true, None, SessionExitReason::Stopped),
            ScheduledRunOutcome::TimedOut
        );
        assert_eq!(
            classify_scheduled_exit(false, None, SessionExitReason::Completed),
            ScheduledRunOutcome::Crashed
        );
        assert_eq!(
            classify_scheduled_exit(false, Some((false, 1)), SessionExitReason::Stopped),
            ScheduledRunOutcome::Finished
        );
    }
}
