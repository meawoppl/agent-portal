//! The reconcile decision: given what Portal wants (the host snapshot) and the
//! worker pods that exist, decide what to create, delete and report.
//!
//! Pure and synchronous so every rule is unit-tested; [`crate::cluster`]
//! applies the result. The controller keeps no state of its own beyond which
//! statuses it already reported: after a restart it rebuilds everything from
//! the pods and the next snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};

use uuid::Uuid;

use crate::api::{SharedWorkerPhase, SharedWorkerSnapshot, SharedWorkerSpec, SharedWorkerStatus};

/// Where a worker pod stands, as read from the cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodState {
    /// Accepted but not running yet (scheduling, image pull, container
    /// creation). `reason` is the waiting reason when the kubelet gave one.
    Pending {
        reason: Option<String>,
    },
    Running,
    /// The proxy exited. Pods never restart (`restartPolicy: Never`); Portal
    /// decides whether the session runs again by bumping its generation.
    Exited {
        exit_code: Option<i32>,
        reason: Option<String>,
    },
}

/// A worker pod the controller owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedPod {
    pub name: String,
    /// The pod's uid, used to make it the owner of its credential.
    pub uid: Option<String>,
    pub session_id: Uuid,
    pub generation: i64,
    pub state: PodState,
    /// Deletion has been requested; the pod is terminating.
    pub deleting: bool,
}

impl ObservedPod {
    /// Whether the pod still holds a session slot.
    fn is_live(&self) -> bool {
        !matches!(self.state, PodState::Exited { .. })
    }
}

/// What to do this pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Workers to start, in snapshot order: claim a credential, then create
    /// the pod.
    pub create: Vec<SharedWorkerSpec>,
    /// Pods to delete, by name.
    pub delete: Vec<String>,
    /// Statuses to report for the generation they describe.
    pub report: Vec<(Uuid, SharedWorkerStatus)>,
    /// Pods holding a session slot, including terminating ones and this
    /// pass's creations, which is the `running` count reported to Portal.
    pub live: u32,
}

/// Decide the next pass. `reported` holds the statuses already accepted by
/// Portal, so a status is sent once per change rather than every pass.
pub fn plan(
    snapshot: &SharedWorkerSnapshot,
    pods: &[ObservedPod],
    reported: &HashMap<Uuid, SharedWorkerStatus>,
) -> Plan {
    let mut plan = Plan::default();
    let workers: HashMap<Uuid, &SharedWorkerSpec> =
        snapshot.workers.iter().map(|w| (w.session_id, w)).collect();
    let mut by_session: BTreeMap<Uuid, Vec<&ObservedPod>> = BTreeMap::new();
    for pod in pods {
        by_session.entry(pod.session_id).or_default().push(pod);
    }

    let mut doomed: HashSet<&str> = HashSet::new();
    for (session_id, session_pods) in &by_session {
        let spec = workers.get(session_id);
        for pod in session_pods {
            if pod.deleting {
                continue;
            }
            let keep = spec.is_some_and(|spec| {
                spec.desired_running && pod.generation == spec.generation && pod.is_live()
            });
            if keep {
                continue;
            }
            // An exited pod of the current generation is reported first and
            // removed once Portal has its final status.
            let current = spec.is_some_and(|spec| pod.generation == spec.generation);
            if current && !pod.is_live() {
                let status = status_of(pod);
                if reported.get(session_id) != Some(&status) {
                    continue;
                }
            }
            doomed.insert(pod.name.as_str());
        }
    }

    // A pod being deleted keeps its slot until it has actually gone: it may
    // run for its whole grace period.
    let live_pods = pods.iter().filter(|pod| pod.is_live()).count();
    let mut live = u32::try_from(live_pods).unwrap_or(u32::MAX);
    let max_sessions = u32::try_from(snapshot.max_sessions.max(0)).unwrap_or(0);

    for spec in &snapshot.workers {
        let session_pods = by_session.get(&spec.session_id);
        let current = session_pods.and_then(|pods| {
            pods.iter()
                .find(|pod| pod.generation == spec.generation && !pod.deleting)
        });
        let any_pod = session_pods.is_some_and(|pods| !pods.is_empty());
        let status = match current {
            // A stop is reported once its pod has gone.
            _ if !spec.desired_running => (!any_pod).then(stopped),
            Some(pod) => Some(status_of(pod)),
            None => {
                // Never run two proxies for one session: wait until every
                // older pod has gone before starting this generation.
                if any_pod {
                    None
                } else if crate::pods::agent_arg(spec.agent_type).is_none() {
                    Some(failed("unsupported_agent"))
                } else if snapshot.draining {
                    Some(pending("draining"))
                } else if live >= max_sessions {
                    Some(pending("capacity"))
                } else {
                    live += 1;
                    plan.create.push(spec.clone());
                    None
                }
            }
        };
        if let Some(mut status) = status {
            status.generation = spec.generation;
            if reported.get(&spec.session_id) != Some(&status) {
                plan.report.push((spec.session_id, status));
            }
        }
    }

    plan.delete = doomed.into_iter().map(str::to_owned).collect();
    plan.delete.sort();
    plan.live = live;
    plan
}

/// The status a pod reports. The generation is filled in by the caller.
fn status_of(pod: &ObservedPod) -> SharedWorkerStatus {
    let mut status = match &pod.state {
        PodState::Pending { reason } => SharedWorkerStatus {
            generation: pod.generation,
            status: SharedWorkerPhase::Pending,
            reason: reason.clone(),
            exit_code: None,
        },
        PodState::Running => SharedWorkerStatus {
            generation: pod.generation,
            status: SharedWorkerPhase::Running,
            reason: None,
            exit_code: None,
        },
        PodState::Exited { exit_code, reason } => SharedWorkerStatus {
            generation: pod.generation,
            status: if *exit_code == Some(0) {
                SharedWorkerPhase::Stopped
            } else {
                SharedWorkerPhase::Failed
            },
            reason: reason.clone(),
            exit_code: *exit_code,
        },
    };
    status.generation = pod.generation;
    status
}

fn stopped() -> SharedWorkerStatus {
    SharedWorkerStatus {
        generation: 0,
        status: SharedWorkerPhase::Stopped,
        reason: None,
        exit_code: None,
    }
}

fn failed(reason: &str) -> SharedWorkerStatus {
    SharedWorkerStatus {
        generation: 0,
        status: SharedWorkerPhase::Failed,
        reason: Some(reason.to_owned()),
        exit_code: None,
    }
}

fn pending(reason: &str) -> SharedWorkerStatus {
    SharedWorkerStatus {
        generation: 0,
        status: SharedWorkerPhase::Pending,
        reason: Some(reason.to_owned()),
        exit_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(n: u128, generation: i64, desired_running: bool) -> SharedWorkerSpec {
        SharedWorkerSpec {
            session_id: Uuid::from_u128(n),
            user_id: Uuid::from_u128(1000 + n),
            generation,
            agent_type: shared::AgentType::Claude,
            desired_running,
            resume: false,
            session_name: format!("s{n}"),
        }
    }

    fn snapshot(workers: Vec<SharedWorkerSpec>, max_sessions: i32) -> SharedWorkerSnapshot {
        SharedWorkerSnapshot {
            draining: false,
            max_sessions,
            workers,
            restart_generation: None,
        }
    }

    fn pod(n: u128, generation: i64, state: PodState) -> ObservedPod {
        ObservedPod {
            name: format!("pw-{n}-{generation}"),
            uid: None,
            session_id: Uuid::from_u128(n),
            generation,
            state,
            deleting: false,
        }
    }

    fn phases(plan: &Plan) -> Vec<(u128, SharedWorkerPhase, Option<&str>)> {
        plan.report
            .iter()
            .map(|(id, s)| (id.as_u128(), s.status, s.reason.as_deref()))
            .collect()
    }

    /// A wanted worker with no pod is started and nothing is reported until
    /// its pod exists.
    #[test]
    fn a_new_worker_is_created() {
        let plan = plan(&snapshot(vec![spec(1, 1, true)], 4), &[], &HashMap::new());
        assert_eq!(plan.create, vec![spec(1, 1, true)]);
        assert!(plan.delete.is_empty() && plan.report.is_empty());
        assert_eq!(plan.live, 1);
    }

    /// Capacity counts live pods plus this pass's creations; the overflow
    /// waits as pending("capacity") in snapshot order.
    #[test]
    fn capacity_is_enforced_in_snapshot_order() {
        let snap = snapshot(
            vec![spec(1, 1, true), spec(2, 1, true), spec(3, 1, true)],
            2,
        );
        let pods = [pod(1, 1, PodState::Running)];
        let plan = plan(&snap, &pods, &HashMap::new());
        assert_eq!(plan.create, vec![spec(2, 1, true)]);
        assert_eq!(
            phases(&plan),
            vec![
                (1, SharedWorkerPhase::Running, None),
                (3, SharedWorkerPhase::Pending, Some("capacity")),
            ]
        );
        assert_eq!(plan.live, 2);
    }

    /// Draining starts nothing new but leaves running workers alone.
    #[test]
    fn draining_keeps_existing_workers_and_starts_none() {
        let mut snap = snapshot(vec![spec(1, 1, true), spec(2, 1, true)], 4);
        snap.draining = true;
        let pods = [pod(1, 1, PodState::Running)];
        let plan = plan(&snap, &pods, &HashMap::new());
        assert!(plan.create.is_empty() && plan.delete.is_empty());
        assert_eq!(
            phases(&plan),
            vec![
                (1, SharedWorkerPhase::Running, None),
                (2, SharedWorkerPhase::Pending, Some("draining")),
            ]
        );
    }

    /// A session missing from the snapshot loses its pod.
    #[test]
    fn an_absent_worker_is_deleted() {
        let pods = [pod(9, 1, PodState::Running)];
        let plan = plan(&snapshot(vec![], 4), &pods, &HashMap::new());
        assert_eq!(plan.delete, vec!["pw-9-1".to_string()]);
        assert_eq!(plan.live, 1);
    }

    /// A pod being stopped holds its slot through its grace period, so a
    /// queued session at capacity waits, both in the pass that deletes it and
    /// while it terminates, and starts only once it has gone.
    #[test]
    fn a_terminating_pod_holds_its_slot_at_capacity() {
        let snap = snapshot(vec![spec(1, 1, false), spec(2, 1, true)], 1);
        let stopping = plan(&snap, &[pod(1, 1, PodState::Running)], &HashMap::new());
        assert_eq!(stopping.delete, vec!["pw-1-1".to_string()]);
        assert!(stopping.create.is_empty());
        assert_eq!(stopping.live, 1);

        let mut terminating = pod(1, 1, PodState::Running);
        terminating.deleting = true;
        let waiting = plan(&snap, &[terminating], &HashMap::new());
        assert!(waiting.create.is_empty() && waiting.delete.is_empty());
        assert_eq!(waiting.live, 1);
        assert_eq!(
            phases(&waiting),
            vec![(2, SharedWorkerPhase::Pending, Some("capacity"))]
        );

        let gone = plan(&snap, &[], &HashMap::new());
        assert_eq!(gone.create, vec![spec(2, 1, true)]);
        assert_eq!(gone.live, 1);
    }

    /// desired_running=false stops the pod, then reports stopped once it is
    /// gone.
    #[test]
    fn a_stop_deletes_then_reports_stopped() {
        let snap = snapshot(vec![spec(1, 3, false)], 4);
        let plan_with_pod = plan(&snap, &[pod(1, 3, PodState::Running)], &HashMap::new());
        assert_eq!(plan_with_pod.delete, vec!["pw-1-3".to_string()]);
        assert!(plan_with_pod.report.is_empty());
        let gone = plan(&snap, &[], &HashMap::new());
        assert_eq!(phases(&gone), vec![(1, SharedWorkerPhase::Stopped, None)]);
        assert_eq!(gone.report[0].1.generation, 3);
    }

    /// A generation bump replaces the pod, but never runs both at once: the
    /// new one starts only after the old one is gone.
    #[test]
    fn a_new_generation_waits_for_the_old_pod() {
        let snap = snapshot(vec![spec(1, 2, true)], 4);
        let first = plan(&snap, &[pod(1, 1, PodState::Running)], &HashMap::new());
        assert_eq!(first.delete, vec!["pw-1-1".to_string()]);
        assert!(first.create.is_empty());
        let mut terminating = pod(1, 1, PodState::Running);
        terminating.deleting = true;
        let second = plan(&snap, &[terminating], &HashMap::new());
        assert!(second.create.is_empty() && second.delete.is_empty());
        let third = plan(&snap, &[], &HashMap::new());
        assert_eq!(third.create, vec![spec(1, 2, true)]);
    }

    /// An exited worker is reported with its exit code, then removed once
    /// Portal accepted that status. It is not restarted.
    #[test]
    fn an_exited_worker_is_reported_then_removed() {
        let snap = snapshot(vec![spec(1, 1, true)], 4);
        let exited = pod(
            1,
            1,
            PodState::Exited {
                exit_code: Some(2),
                reason: Some("Error".into()),
            },
        );
        let first = plan(&snap, std::slice::from_ref(&exited), &HashMap::new());
        assert!(first.delete.is_empty() && first.create.is_empty());
        assert_eq!(
            phases(&first),
            vec![(1, SharedWorkerPhase::Failed, Some("Error"))]
        );
        assert_eq!(first.report[0].1.exit_code, Some(2));
        assert_eq!(first.live, 0);

        let reported: HashMap<_, _> = first.report.into_iter().collect();
        let second = plan(&snap, &[exited], &reported);
        assert_eq!(second.delete, vec!["pw-1-1".to_string()]);
        assert!(second.report.is_empty() && second.create.is_empty());
    }

    /// A clean exit reports stopped.
    #[test]
    fn a_clean_exit_is_stopped() {
        let exited = pod(
            1,
            1,
            PodState::Exited {
                exit_code: Some(0),
                reason: Some("Completed".into()),
            },
        );
        let plan = plan(
            &snapshot(vec![spec(1, 1, true)], 4),
            &[exited],
            &HashMap::new(),
        );
        assert_eq!(plan.report[0].1.status, SharedWorkerPhase::Stopped);
    }

    /// A status Portal already has is not sent again.
    #[test]
    fn unchanged_statuses_are_not_resent() {
        let snap = snapshot(vec![spec(1, 1, true)], 4);
        let pods = [pod(
            1,
            1,
            PodState::Pending {
                reason: Some("ContainerCreating".into()),
            },
        )];
        let first = plan(&snap, &pods, &HashMap::new());
        assert_eq!(
            phases(&first),
            vec![(1, SharedWorkerPhase::Pending, Some("ContainerCreating"))]
        );
        let reported: HashMap<_, _> = first.report.into_iter().collect();
        assert!(plan(&snap, &pods, &reported).report.is_empty());
    }

    /// A negative or zero limit admits nothing.
    #[test]
    fn a_zero_limit_admits_nothing() {
        let plan = plan(&snapshot(vec![spec(1, 1, true)], 0), &[], &HashMap::new());
        assert!(plan.create.is_empty());
        assert_eq!(
            phases(&plan),
            vec![(1, SharedWorkerPhase::Pending, Some("capacity"))]
        );
    }

    /// Shared hosts run Claude and Codex only; anything else is reported
    /// failed and never started.
    #[test]
    fn unsupported_agents_fail_without_a_pod() {
        let mut muse = spec(1, 1, true);
        muse.agent_type = shared::AgentType::Muse;
        let plan = plan(&snapshot(vec![muse], 4), &[], &HashMap::new());
        assert!(plan.create.is_empty());
        assert_eq!(
            phases(&plan),
            vec![(1, SharedWorkerPhase::Failed, Some("unsupported_agent"))]
        );
    }
}
