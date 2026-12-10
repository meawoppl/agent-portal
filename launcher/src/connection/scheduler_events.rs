use super::supervisor::{Delivery, WorkIdentity};
use crate::scheduler::Scheduler;
use shared::LauncherToServer;
use tracing::{info, warn};
use uuid::Uuid;

pub(super) fn due_tasks(scheduler: &mut Scheduler) -> Vec<Delivery> {
    let mut deliveries = Vec::new();

    for task_to_fire in scheduler.fire_due_tasks() {
        let mut frames = Vec::new();
        info!(
            "Firing scheduled task '{}' ({})",
            task_to_fire.config.fields.name, task_to_fire.config.id
        );
        let msg = LauncherToServer::RequestLaunch {
            durable: scheduler.durable_launch_epoch().is_some(),
            request_id: task_to_fire.request_id,
            working_directory: task_to_fire.config.fields.launch.working_directory.clone(),
            session_name: task_to_fire
                .config
                .fields
                .launch
                .session_name
                .clone()
                .or_else(|| Some(task_to_fire.config.fields.name.clone())),
            claude_args: task_to_fire.config.fields.launch.claude_args.clone(),
            agent_type: task_to_fire.config.fields.launch.agent_type,
            scheduled_task_id: Some(task_to_fire.config.id),
            last_session_id: task_to_fire.config.last_session_id,
            continuation_id: None,
            worktree: task_to_fire.config.fields.launch.worktree.clone(),
        };
        frames.push(msg);
        deliveries.push(Delivery {
            label: format!("scheduled task {}", task_to_fire.config.id),
            identity: WorkIdentity::Task {
                id: task_to_fire.config.id,
                fields: task_to_fire.config.fields.clone(),
            },
            frames,
        });
    }

    deliveries
}

pub(super) fn due_prompts(scheduler: &mut Scheduler, durable: bool) -> Vec<Delivery> {
    let mut deliveries = Vec::new();

    for prompt in scheduler.ready_prompts() {
        let session_id = prompt.session_id;
        let task_id = prompt.task_id;
        let content = prompt.prompt;
        let mut frames = Vec::new();
        info!(
            "Injecting prompt for task {} into session {}",
            task_id, session_id
        );

        let started = LauncherToServer::ScheduledRunStarted {
            report_required: true,
            task_id,
            session_id,
            run_id: scheduler.run_id(&session_id),
        };
        frames.push(started);

        let run_id = scheduler.run_id(&session_id);
        let inject = match run_id.filter(|_| durable) {
            Some(run_id) => LauncherToServer::ApplyScheduledInput {
                operation_id: Uuid::new_v4(),
                run_id,
                session_id,
                content,
            },
            None => LauncherToServer::InjectInput {
                session_id,
                content,
                scheduled_run_id: run_id,
            },
        };
        frames.push(inject);
        deliveries.push(Delivery {
            label: format!("scheduled prompt {task_id} for {session_id}"),
            identity: WorkIdentity::Task {
                id: task_id,
                fields: prompt.task_fields,
            },
            frames,
        });
    }

    deliveries
}

pub(super) fn continuation_delivery_frames(
    scheduler: &mut Scheduler,
    continuation_id: Uuid,
    session_id: Uuid,
    prompt: String,
) -> Vec<LauncherToServer> {
    if scheduler.uses_continuation_receipt(continuation_id) {
        vec![LauncherToServer::ApplyContinuation {
            continuation_id,
            session_id,
        }]
    } else {
        vec![
            LauncherToServer::InjectInput {
                session_id,
                content: prompt,
                scheduled_run_id: None,
            },
            LauncherToServer::ContinuationFired {
                continuation_id,
                session_id,
            },
        ]
    }
}

pub(super) fn due_continuations(scheduler: &mut Scheduler, running: &[Uuid]) -> Vec<Delivery> {
    let mut deliveries = Vec::new();

    for continuation in scheduler.ready_continuations() {
        let mut frames = Vec::new();
        if running.contains(&continuation.session_id) {
            info!(
                "Injecting continuation {} into still-running session {}",
                continuation.id, continuation.session_id
            );
            frames = continuation_delivery_frames(
                scheduler,
                continuation.id,
                continuation.session_id,
                continuation.prompt,
            );
        } else if let Some(working_directory) = continuation.working_directory.clone() {
            info!(
                "Relaunching session {} for continuation {}",
                continuation.session_id, continuation.id
            );
            let request_id = scheduler.register_continuation_launch(&continuation);
            let relaunch = LauncherToServer::RequestLaunch {
                durable: scheduler.durable_launch_epoch().is_some(),
                request_id,
                working_directory,
                session_name: continuation.session_name.clone(),
                claude_args: continuation.claude_args.clone(),
                agent_type: continuation.agent_type,
                scheduled_task_id: None,
                last_session_id: Some(continuation.session_id),
                continuation_id: Some(continuation.id),
                worktree: shared::WorktreeMode::None,
            };
            frames.push(relaunch);
        } else {
            let reason = "local agent process was no longer running and this launcher did not receive resume metadata".to_string();
            warn!(
                "Dropping continuation {} for session {}: {}",
                continuation.id, continuation.session_id, reason
            );
            let dropped = LauncherToServer::ContinuationDropped {
                continuation_id: continuation.id,
                session_id: continuation.session_id,
                reason,
            };
            frames.push(dropped);
        }
        deliveries.push(Delivery {
            label: format!("continuation {}", continuation.id),
            identity: WorkIdentity::Continuation(continuation.original),
            frames,
        });
    }

    deliveries
}
