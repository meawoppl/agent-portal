//! Connection-owned delivery state. Only work never attempted on a socket may
//! be retried without a backend delivery identity. A continuation with a
//! durable receipt re-enters through the fresh schedule snapshot on reconnect.
use shared::{ContinuationConfig, LauncherToServer, ScheduledTaskConfig, ScheduledTaskFields};
use std::collections::{HashMap, VecDeque};
use uuid::Uuid;

#[derive(Clone)]
pub(super) enum WorkIdentity {
    Notification,
    Task {
        id: Uuid,
        fields: ScheduledTaskFields,
    },
    Continuation(ContinuationConfig),
}

#[derive(Clone)]
pub(super) struct Delivery {
    pub identity: WorkIdentity,
    pub label: String,
    pub frames: Vec<LauncherToServer>,
}

impl Delivery {
    fn durable_launch_id(&self) -> Option<Uuid> {
        match self.frames.as_slice() {
            [LauncherToServer::RequestLaunch {
                durable: true,
                request_id,
                ..
            }] => Some(*request_id),
            _ => None,
        }
    }

    fn scheduled_input_id(&self) -> Option<Uuid> {
        match self.frames.last() {
            Some(LauncherToServer::ApplyScheduledInput { operation_id, .. }) => Some(*operation_id),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct LauncherConnectionSupervisor {
    pending: VecDeque<Delivery>,
    tasks: Option<HashMap<Uuid, ScheduledTaskConfig>>,
    continuations: Option<HashMap<Uuid, ContinuationConfig>>,
    cancelled_launches: Vec<Uuid>,
    durable_launches: HashMap<Uuid, Delivery>,
    cancelled_durable_launches: Vec<Uuid>,
    scheduled_inputs: VecDeque<Delivery>,
}

impl LauncherConnectionSupervisor {
    /// RegisterAck is not a schedule snapshot. Gate queued work until its
    /// authoritative sync arrives, including empty snapshots after cancellation.
    pub fn reconnect(&mut self) {
        self.tasks = None;
        self.continuations = None;
    }

    pub fn replay_durable_launches(&mut self, supported: bool) {
        self.pending.retain(|delivery| {
            let Some(id) = delivery.durable_launch_id() else {
                return true;
            };
            if self.durable_launches.contains_key(&id) {
                return false;
            }
            if !supported {
                self.cancelled_launches.push(id);
            }
            supported
        });
        if supported {
            self.pending.extend(self.durable_launches.values().cloned());
        }
    }

    pub fn replay_scheduled_inputs(&mut self, supported: bool) {
        self.pending.retain(|delivery| {
            delivery.scheduled_input_id().is_none_or(|id| {
                supported
                    && !self
                        .scheduled_inputs
                        .iter()
                        .any(|sent| sent.scheduled_input_id() == Some(id))
            })
        });
        if supported {
            let mut replay = self.scheduled_inputs.clone();
            replay.append(&mut self.pending);
            self.pending = replay;
        }
    }

    pub fn observe(&mut self, message: &shared::ServerToLauncher) {
        match message {
            shared::ServerToLauncher::LaunchOperationReceipt { request_id, result }
                if *result != shared::DurableLaunchResult::Retry =>
            {
                self.durable_launches.remove(request_id);
                self.pending
                    .retain(|delivery| delivery.durable_launch_id() != Some(*request_id));
            }
            shared::ServerToLauncher::ScheduledInputReceipt {
                operation_id,
                receipt,
            } if *receipt != shared::LauncherInputReceipt::Retry => {
                self.scheduled_inputs
                    .retain(|delivery| delivery.scheduled_input_id() != Some(*operation_id));
                self.pending
                    .retain(|delivery| delivery.scheduled_input_id() != Some(*operation_id));
            }
            shared::ServerToLauncher::ScheduleSync { tasks } => {
                self.tasks = Some(tasks.iter().map(|task| (task.id, task.clone())).collect());
            }
            shared::ServerToLauncher::ContinuationSync { continuations } => {
                self.continuations =
                    Some(continuations.iter().map(|c| (c.id, c.clone())).collect());
            }
            _ => {}
        }
    }

    pub fn schedule_ready(&self) -> bool {
        self.tasks.is_some()
    }
    pub fn continuations_ready(&self) -> bool {
        self.continuations.is_some()
    }
    pub fn cancelled_launches(&mut self) -> Vec<Uuid> {
        std::mem::take(&mut self.cancelled_launches)
    }

    pub fn cancelled_durable_launches(&mut self) -> Vec<Uuid> {
        std::mem::take(&mut self.cancelled_durable_launches)
    }

    fn authorized(&self, identity: &WorkIdentity) -> Option<bool> {
        match identity {
            WorkIdentity::Notification => Some(true),
            WorkIdentity::Task { id, fields } => self.tasks.as_ref().map(|tasks| {
                tasks
                    .get(id)
                    .is_some_and(|task| task.enabled && task.fields == *fields)
            }),
            WorkIdentity::Continuation(original) => self
                .continuations
                .as_ref()
                .map(|continuations| continuations.get(&original.id) == Some(original)),
        }
    }

    pub fn extend(&mut self, deliveries: impl IntoIterator<Item = Delivery>) {
        self.pending.extend(deliveries);
    }

    /// A failed send may have reached the peer. Only operations with durable
    /// identities can be reconciled after a write failure. Preserve untouched
    /// operations for the next connection.
    pub async fn flush<E: std::fmt::Display>(
        &mut self,
        mut send: impl AsyncFnMut(LauncherToServer) -> Result<(), E>,
    ) -> bool {
        while let Some(front) = self.pending.front() {
            let Some(authorized) = self.authorized(&front.identity) else {
                break;
            };
            let Some(delivery) = self.pending.pop_front() else {
                break;
            };
            if !authorized {
                tracing::info!(operation = %delivery.label, "Discarding queued work removed, disabled or edited in authoritative sync");
                if let Some(id) = delivery
                    .durable_launch_id()
                    .filter(|id| self.durable_launches.contains_key(id))
                {
                    self.cancelled_durable_launches.push(id);
                    continue;
                }
                if let Some(id) = delivery.scheduled_input_id() {
                    self.scheduled_inputs
                        .retain(|sent| sent.scheduled_input_id() != Some(id));
                }
                for frame in delivery.frames {
                    if let LauncherToServer::RequestLaunch { request_id, .. } = frame {
                        self.cancelled_launches.push(request_id);
                    }
                }
                continue;
            }
            if let Some(id) = delivery.durable_launch_id() {
                self.durable_launches
                    .entry(id)
                    .or_insert_with(|| delivery.clone());
            }
            let scheduled_id = delivery.scheduled_input_id();
            if let Some(id) = scheduled_id {
                if !self
                    .scheduled_inputs
                    .iter()
                    .any(|sent| sent.scheduled_input_id() == Some(id))
                {
                    self.scheduled_inputs.push_back(delivery.clone());
                }
            }
            for frame in delivery.frames {
                let durable = scheduled_id.is_some()
                    || matches!(
                        &frame,
                        LauncherToServer::RequestLaunch { durable: true, .. }
                            | LauncherToServer::ApplyContinuation { .. }
                    );
                if let Err(error) = send(frame).await {
                    if durable {
                        tracing::warn!(operation = %delivery.label, %error, "Operation receipt unavailable; reconciling after reconnect");
                    } else {
                        tracing::error!(
                            operation = %delivery.label, %error,
                            untouched_operations = self.pending.len(),
                            "LAUNCHER_DELIVERY_AMBIGUOUS: delivery may have reached the server; not replaying this operation; reconnecting with untouched work retained"
                        );
                    }
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn delivery(id: Uuid, frames: usize) -> Delivery {
        Delivery {
            label: id.to_string(),
            identity: WorkIdentity::Notification,
            frames: (0..frames)
                .map(|_| LauncherToServer::InjectInput {
                    session_id: id,
                    content: "prompt".into(),
                    scheduled_run_id: None,
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn failure_discards_ambiguous_operation_but_retains_untouched_tail() {
        let mut supervisor = LauncherConnectionSupervisor::default();
        let first = Uuid::new_v4();
        let ambiguous = Uuid::new_v4();
        let untouched = Uuid::new_v4();
        supervisor.extend([
            delivery(first, 1),
            delivery(ambiguous, 2),
            delivery(untouched, 1),
        ]);
        let mut attempts = Vec::new();
        assert!(
            !supervisor
                .flush(async |frame| {
                    let LauncherToServer::InjectInput { session_id, .. } = frame else {
                        panic!()
                    };
                    attempts.push(session_id);
                    if session_id == ambiguous {
                        Err(std::io::Error::other("socket lost"))
                    } else {
                        Ok(())
                    }
                })
                .await
        );
        assert_eq!(attempts, [first, ambiguous]);
        assert!(
            supervisor
                .flush(async |frame| {
                    let LauncherToServer::InjectInput { session_id, .. } = frame else {
                        panic!()
                    };
                    attempts.push(session_id);
                    Ok::<_, std::io::Error>(())
                })
                .await
        );
        assert_eq!(attempts, [first, ambiguous, untouched]);
        assert!(supervisor.pending.is_empty());
    }
    #[tokio::test]
    async fn failure_after_first_frame_never_replays_partial_operation() {
        let mut supervisor = LauncherConnectionSupervisor::default();
        let partial = Uuid::new_v4();
        let tail = Uuid::new_v4();
        supervisor.extend([delivery(partial, 3), delivery(tail, 1)]);
        let mut attempts = 0;
        assert!(
            !supervisor
                .flush(async |_| {
                    attempts += 1;
                    if attempts == 2 {
                        Err(std::io::Error::other("ack write failed"))
                    } else {
                        Ok(())
                    }
                })
                .await
        );
        assert_eq!(attempts, 2);
        assert!(
            supervisor
                .flush(async |frame| {
                    let LauncherToServer::InjectInput { session_id, .. } = frame else {
                        panic!()
                    };
                    assert_eq!(session_id, tail);
                    Ok::<_, std::io::Error>(())
                })
                .await
        );
    }
    fn task() -> ScheduledTaskConfig {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "name": "test", "cron_expression": "* * * * *",
            "working_directory": "/tmp", "prompt": "original", "enabled": true
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn reconnect_waits_for_authoritative_sync_and_discards_cancelled_or_edited_work() {
        for mutation in ["deleted", "disabled", "edited", "unchanged"] {
            let original = task();
            let mut supervisor = LauncherConnectionSupervisor::default();
            supervisor.observe(&shared::ServerToLauncher::ScheduleSync {
                tasks: vec![original.clone()],
            });
            let mut queued = delivery(original.id, 1);
            queued.identity = WorkIdentity::Task {
                id: original.id,
                fields: original.fields.clone(),
            };
            supervisor.extend([queued]);
            supervisor.reconnect();
            assert!(
                supervisor
                    .flush(async |_| -> Result<(), std::io::Error> { panic!("must wait for sync") })
                    .await
            );
            assert_eq!(supervisor.pending.len(), 1);
            let mut current = original.clone();
            if mutation == "disabled" {
                current.enabled = false;
            }
            if mutation == "edited" {
                current.fields.prompt = "replacement".into();
            }
            supervisor.observe(&shared::ServerToLauncher::ScheduleSync {
                tasks: if mutation == "deleted" {
                    vec![]
                } else {
                    vec![current]
                },
            });
            let mut sent = 0;
            assert!(
                supervisor
                    .flush(async |_| {
                        sent += 1;
                        Ok::<_, std::io::Error>(())
                    })
                    .await
            );
            assert_eq!(sent, usize::from(mutation == "unchanged"), "{mutation}");
            assert!(supervisor.pending.is_empty());
        }
    }

    #[tokio::test]
    async fn cancelled_continuation_cannot_run_after_reconnect() {
        let config: ContinuationConfig = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "session_id": Uuid::new_v4(),
            "reset_at": "2026-01-01T00:00:00Z", "prompt": "continue"
        }))
        .unwrap();
        let mut supervisor = LauncherConnectionSupervisor::default();
        let mut queued = delivery(config.session_id, 2);
        queued.identity = WorkIdentity::Continuation(config);
        supervisor.extend([queued]);
        supervisor.reconnect();
        assert!(
            supervisor
                .flush(async |_| -> Result<(), std::io::Error> { panic!("must wait for sync") })
                .await
        );
        supervisor.observe(&shared::ServerToLauncher::ContinuationSync {
            continuations: vec![],
        });
        assert!(
            supervisor
                .flush(async |_| -> Result<(), std::io::Error> {
                    panic!("cancelled continuation must not send")
                })
                .await
        );
        assert!(supervisor.pending.is_empty());
    }
    #[tokio::test]
    async fn scheduled_input_replay_preserves_order_and_retires_receipts() {
        let original = task();
        let session_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        let mut supervisor = LauncherConnectionSupervisor::default();
        let snapshot = shared::ServerToLauncher::ScheduleSync {
            tasks: vec![original.clone()],
        };
        supervisor.observe(&snapshot);
        supervisor.extend(ids.into_iter().map(|operation_id| Delivery {
            identity: WorkIdentity::Task {
                id: original.id,
                fields: original.fields.clone(),
            },
            label: operation_id.to_string(),
            frames: vec![LauncherToServer::ApplyScheduledInput {
                operation_id,
                run_id,
                session_id,
                content: "prompt".into(),
            }],
        }));
        assert!(!supervisor.flush(async |frame| {
            if matches!(frame, LauncherToServer::ApplyScheduledInput { operation_id, .. } if operation_id == ids[1]) {
                Err("lost connection")
            } else {
                Ok(())
            }
        }).await);

        supervisor.reconnect();
        supervisor.replay_scheduled_inputs(true);
        supervisor.observe(&snapshot);
        let mut replay = Vec::new();
        assert!(
            supervisor
                .flush(async |frame| {
                    let LauncherToServer::ApplyScheduledInput { operation_id, .. } = frame else {
                        panic!()
                    };
                    replay.push(operation_id);
                    Ok::<(), &str>(())
                })
                .await
        );
        assert_eq!(replay, ids);
        for operation_id in ids {
            supervisor.observe(&shared::ServerToLauncher::ScheduledInputReceipt {
                operation_id,
                receipt: shared::LauncherInputReceipt::Applied { input_seq: 1 },
            });
        }
        assert!(supervisor.scheduled_inputs.is_empty());
    }

    #[tokio::test]
    async fn durable_launch_replays_same_id_only_until_terminal_receipt() {
        let original = task();
        let id = Uuid::new_v4();
        let mut supervisor = LauncherConnectionSupervisor::default();
        supervisor.observe(&shared::ServerToLauncher::ScheduleSync {
            tasks: vec![original.clone()],
        });
        supervisor.extend([Delivery {
            label: "durable launch".into(),
            identity: WorkIdentity::Task {
                id: original.id,
                fields: original.fields.clone(),
            },
            frames: vec![LauncherToServer::RequestLaunch {
                durable: true,
                request_id: id,
                working_directory: "/tmp".into(),
                session_name: None,
                claude_args: vec![],
                agent_type: shared::AgentType::Codex,
                scheduled_task_id: Some(original.id),
                last_session_id: None,
                continuation_id: None,
                worktree: shared::WorktreeMode::None,
            }],
        }]);
        assert!(
            !supervisor
                .flush(async |_| Err("connection failed before confirmation"))
                .await
        );
        supervisor.reconnect();
        supervisor.replay_durable_launches(true);
        assert!(
            supervisor
                .flush(async |_| -> Result<(), &str> { panic!("await authoritative sync") })
                .await
        );

        supervisor.reconnect();
        supervisor.replay_durable_launches(false);
        assert!(
            supervisor.pending.is_empty(),
            "legacy peer cannot safely replay a durable launch"
        );
        supervisor.reconnect();
        supervisor.replay_durable_launches(true);
        supervisor.observe(&shared::ServerToLauncher::ScheduleSync {
            tasks: vec![original],
        });
        let mut sent = Vec::new();
        assert!(
            supervisor
                .flush(async |frame| {
                    let LauncherToServer::RequestLaunch { request_id, .. } = frame else {
                        panic!()
                    };
                    sent.push(request_id);
                    Ok::<(), &str>(())
                })
                .await
        );
        assert_eq!(sent, [id]);

        supervisor.observe(&shared::ServerToLauncher::LaunchOperationReceipt {
            request_id: id,
            result: shared::DurableLaunchResult::Spawned {
                session_id: Uuid::new_v4(),
            },
        });
        supervisor.reconnect();
        supervisor.replay_durable_launches(true);
        assert!(supervisor.pending.is_empty());
        assert!(supervisor.durable_launches.is_empty());
    }

    #[tokio::test]
    async fn removed_task_releases_its_pending_launch_request() {
        let original = task();
        let request_id = Uuid::new_v4();
        let mut supervisor = LauncherConnectionSupervisor::default();
        supervisor.extend([Delivery {
            label: "cancelled launch".into(),
            identity: WorkIdentity::Task {
                id: original.id,
                fields: original.fields.clone(),
            },
            frames: vec![LauncherToServer::RequestLaunch {
                durable: false,
                request_id,
                working_directory: original.fields.launch.working_directory,
                session_name: None,
                claude_args: vec![],
                agent_type: shared::AgentType::Claude,
                scheduled_task_id: Some(original.id),
                last_session_id: None,
                continuation_id: None,
                worktree: shared::WorktreeMode::None,
            }],
        }]);
        supervisor.observe(&shared::ServerToLauncher::ScheduleSync { tasks: vec![] });
        assert!(
            supervisor
                .flush(async |_| -> Result<(), std::io::Error> {
                    panic!("removed task must not launch")
                })
                .await
        );
        assert_eq!(supervisor.cancelled_launches(), [request_id]);
        assert!(supervisor.cancelled_launches().is_empty());
    }
}
