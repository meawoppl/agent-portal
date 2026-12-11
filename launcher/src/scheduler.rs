use chrono::{DateTime, Utc};
use shared::{ContinuationConfig, ScheduledTaskConfig};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Delay before sending the prompt after session spawn.
/// Gives the proxy time to connect and register the session row.
const PROMPT_DELAY: Duration = Duration::from_secs(5);
const CONTINUATION_RESET_SKEW_SECS: i64 = 120;

/// Seconds to wait past a continuation's `reset_at` before firing it.
///
/// Usage-limit resets wait `CONTINUATION_RESET_SKEW_SECS`: the reset time Claude
/// reports is approximate and firing early re-trips the limit. Overload retries
/// fire with no skew — the backend already encoded the intended (immediate/60s/
/// 300s) delay in `reset_at`, and the CLI backs off internally, so any extra
/// wait here would defeat the "retry immediately" intent.
fn continuation_skew_secs(reason: &str) -> i64 {
    match shared::ContinuationReason::from_wire(reason) {
        Some(shared::ContinuationReason::Overloaded) => 0,
        // `Limit` and any legacy/unknown reason wait the full skew — matches the
        // historical `else` default (see `ContinuationReason`'s unknown-value
        // policy).
        Some(shared::ContinuationReason::Limit) | None => CONTINUATION_RESET_SKEW_SECS,
    }
}

struct ActiveTask {
    config: ScheduledTaskConfig,
    next_fire: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingLaunchKind {
    ScheduledTask {
        task_id: Uuid,
    },
    Continuation {
        continuation_id: Uuid,
        session_id: Uuid,
        prompt: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingLaunchInfo {
    pub last_session_id: Option<Uuid>,
    pub kind: PendingLaunchKind,
}

struct PendingLaunch {
    task_fields: Option<shared::ScheduledTaskFields>,
    kind: PendingLaunchKind,
    pub last_session_id: Option<Uuid>,
    prompt: String,
}

pub struct PendingPrompt {
    pub task_fields: shared::ScheduledTaskFields,
    pub session_id: Uuid,
    pub task_id: Uuid,
    pub prompt: String,
    send_at: Instant,
}

#[derive(Clone)]
pub struct ReadyContinuation {
    pub original: ContinuationConfig,
    pub id: Uuid,
    pub session_id: Uuid,
    pub prompt: String,
    pub working_directory: Option<String>,
    pub session_name: Option<String>,
    pub claude_args: Vec<String>,
    pub agent_type: shared::AgentType,
}

pub struct RunningInfo {
    pub task_id: Uuid,
    pub started_at: Instant,
    max_runtime: Duration,
    pub timed_out: bool,
    pub run_id: Uuid,
    pub terminal: Option<(bool, u32)>,
}

pub struct TaskToFire {
    pub request_id: Uuid,
    pub config: ScheduledTaskConfig,
}

pub struct Scheduler {
    tasks: Vec<ActiveTask>,
    requested_runs: HashSet<Uuid>,
    pending_launches: HashMap<Uuid, PendingLaunch>,
    durable_launch_epoch: Option<Uuid>,
    durable_launch_results: HashMap<Uuid, shared::LauncherToServer>,
    running: HashMap<Uuid, RunningInfo>,
    pending_prompts: Vec<PendingPrompt>,
    continuations: Vec<ContinuationConfig>,
    /// A reconnect snapshot can precede the result of an already attempted
    /// injection. Keep its ID claimed until an authoritative sync omits it;
    /// an elapsed timeout is not evidence that retrying is safe.
    claimed_continuations: HashSet<Uuid>,
    durable_continuations: bool,
    awaiting_continuation_receipts: HashSet<Uuid>,
    /// Last session spawned per task, tracked locally so continue-mode firings
    /// resume the right conversation even within a single launcher connection.
    ///
    /// `ScheduledTaskConfig.last_session_id` only refreshes on `ScheduleSync`
    /// (task edit / launcher reconnect), so after a run completes the config
    /// copy is stale until the next sync. This map is updated on every spawn and
    /// takes precedence, with the config value as the cross-reconnect fallback.
    last_session_by_task: HashMap<Uuid, Uuid>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self {
            tasks: Vec::new(),
            requested_runs: HashSet::new(),
            pending_launches: HashMap::new(),
            durable_launch_epoch: None,
            durable_launch_results: HashMap::new(),
            running: HashMap::new(),
            pending_prompts: Vec::new(),
            continuations: Vec::new(),
            claimed_continuations: HashSet::new(),
            durable_continuations: false,
            awaiting_continuation_receipts: HashSet::new(),
            last_session_by_task: HashMap::new(),
        }
    }

    /// Replace task configs from ScheduleSync. Preserves running session state.
    pub fn update_tasks(&mut self, configs: Vec<ScheduledTaskConfig>) {
        self.tasks = configs
            .into_iter()
            .map(|config| {
                // Keep the clock armed even during a run. fire_due_tasks handles
                // overlap; suppressing this here permanently stalls a task after
                // a reconnect sync followed by the running session exiting.
                let next_fire = if config.enabled {
                    compute_next_fire(&config.fields.cron_expression, &config.fields.timezone)
                } else {
                    None
                };
                if let Some(ref next) = next_fire {
                    info!("Task '{}': next fire at {}", config.fields.name, next);
                }
                ActiveTask { config, next_fire }
            })
            .collect();

        self.requested_runs.retain(|id| {
            self.tasks
                .iter()
                .any(|task| task.config.enabled && task.config.id == *id)
        });

        info!("Schedule updated: {} task(s)", self.tasks.len());
    }

    pub fn request_run(&mut self, task_id: Uuid) {
        if self
            .tasks
            .iter()
            .any(|task| task.config.enabled && task.config.id == task_id)
        {
            self.requested_runs.insert(task_id);
        }
    }

    /// Duration until the next task fires. None if no tasks are scheduled.
    pub fn next_fire_duration(&self) -> Option<Duration> {
        if !self.requested_runs.is_empty() {
            return Some(Duration::ZERO);
        }
        let now = Utc::now();
        self.tasks
            .iter()
            .filter_map(|t| t.next_fire)
            .filter_map(|next| {
                if next <= now {
                    Some(Duration::ZERO)
                } else {
                    (next - now).to_std().ok()
                }
            })
            .min()
    }

    /// Duration until the next pending prompt is ready. None if no prompts pending.
    pub fn next_prompt_duration(&self) -> Option<Duration> {
        let now = Instant::now();
        self.pending_prompts
            .iter()
            .map(|p| p.send_at.saturating_duration_since(now))
            .min()
    }

    pub fn reconnect_continuations(&mut self, durable: bool) {
        self.durable_continuations = durable;
        if durable {
            for id in self.awaiting_continuation_receipts.drain() {
                self.claimed_continuations.remove(&id);
            }
        }
    }

    pub fn uses_continuation_receipt(&mut self, id: Uuid) -> bool {
        if self.durable_continuations {
            self.awaiting_continuation_receipts.insert(id);
        }
        self.durable_continuations
    }

    pub fn received_continuation_receipt(&mut self, id: Uuid) {
        self.awaiting_continuation_receipts.remove(&id);
        self.claimed_continuations.remove(&id);
    }

    pub fn update_continuations(&mut self, continuations: Vec<ContinuationConfig>) {
        info!(
            "Continuation schedule updated: {} one-shot continuation(s)",
            continuations.len()
        );
        let ids: HashSet<_> = continuations.iter().map(|c| c.id).collect();
        self.claimed_continuations.retain(|id| ids.contains(id));
        self.awaiting_continuation_receipts
            .retain(|id| ids.contains(id));
        self.continuations = continuations
            .into_iter()
            .filter(|c| !self.claimed_continuations.contains(&c.id))
            .collect();
    }

    pub fn next_continuation_duration(&self) -> Option<Duration> {
        let now = Utc::now();
        self.continuations
            .iter()
            .filter_map(|c| {
                DateTime::parse_from_rfc3339(&c.reset_at).ok().map(|dt| {
                    dt.with_timezone(&Utc)
                        + chrono::Duration::seconds(continuation_skew_secs(&c.reason))
                })
            })
            .map(|next| {
                if next <= now {
                    Duration::ZERO
                } else {
                    (next - now).to_std().unwrap_or(Duration::ZERO)
                }
            })
            .min()
    }

    pub fn ready_continuations(&mut self) -> Vec<ReadyContinuation> {
        let now = Utc::now();
        let mut ready = Vec::new();
        self.continuations.retain(|c| {
            let due = DateTime::parse_from_rfc3339(&c.reset_at)
                .ok()
                .map(|dt| {
                    dt.with_timezone(&Utc)
                        + chrono::Duration::seconds(continuation_skew_secs(&c.reason))
                        <= now
                })
                .unwrap_or(false);
            if due {
                self.claimed_continuations.insert(c.id);
                ready.push(ReadyContinuation {
                    original: c.clone(),
                    id: c.id,
                    session_id: c.session_id,
                    prompt: c.prompt.clone(),
                    working_directory: c.working_directory.clone(),
                    session_name: c.session_name.clone(),
                    claude_args: c.claude_args.clone(),
                    agent_type: c.agent_type,
                });
                false
            } else {
                true
            }
        });
        ready
    }

    /// Find and return tasks that are due to fire. Advances next_fire times.
    ///
    /// Session-mode decides what a due firing does:
    /// - `Fresh` (default): launch a brand-new session (`last_session_id: None`).
    ///   If a prior run is still active, skip this firing (overlap policy).
    /// - `Continue`: if the task's current session is still active, inject the
    ///   prompt into it (no new launch). Otherwise relaunch resuming the prior
    ///   session id when one exists (the agent's native `--resume` / thread
    ///   resume), or launch fresh on the very first run.
    pub fn fire_due_tasks(&mut self) -> Vec<TaskToFire> {
        let now = Utc::now();
        // task_id -> session_id of a currently-running run for that task.
        let active_session_by_task: HashMap<Uuid, Uuid> = self
            .running
            .iter()
            .map(|(session_id, info)| (info.task_id, *session_id))
            .collect();

        let mut to_fire = Vec::new();
        let mut new_pending = Vec::new();
        let mut new_prompts = Vec::new();

        for task in &mut self.tasks {
            let task_id = task.config.id;
            let requested = self.requested_runs.remove(&task_id);
            let due = task.next_fire.is_some_and(|next| next <= now);
            if !due && !requested {
                continue;
            }

            // A manual firing leaves the cron clock alone. If both coincide,
            // consume the cron tick and dispatch the task only once.
            if due {
                task.next_fire = compute_next_fire(
                    &task.config.fields.cron_expression,
                    &task.config.fields.timezone,
                );
                if let Some(next) = task.next_fire {
                    info!("Task '{}': next fire at {}", task.config.fields.name, next);
                }
            }

            if self
                .pending_launches
                .values()
                .any(|launch| launch.kind == PendingLaunchKind::ScheduledTask { task_id })
            {
                continue;
            }

            let is_continue = task.config.fields.session_mode == shared::SessionMode::Continue;
            let active_session = active_session_by_task.get(&task_id).copied();

            match (is_continue, active_session) {
                // Continue mode, prior run still active: inject into it instead
                // of launching a second session.
                (true, Some(session_id)) => {
                    info!(
                        "Continue task '{}': injecting into active session {}",
                        task.config.fields.name, session_id
                    );
                    new_prompts.push(PendingPrompt {
                        task_fields: task.config.fields.clone(),
                        session_id,
                        task_id,
                        prompt: task.config.fields.prompt.clone(),
                        // No spawn delay: the session is already registered.
                        send_at: Instant::now(),
                    });
                    continue;
                }
                // Fresh mode with a prior run still active: overlap policy skips.
                (false, Some(_)) => {
                    info!(
                        "Skipping task '{}': previous run still active",
                        task.config.fields.name
                    );
                    continue;
                }
                // No active run: launch. Continue mode resumes the prior session
                // (or launches fresh on the first run); fresh mode always starts
                // a brand-new session.
                (_, None) => {}
            }

            let last_session_id = if is_continue {
                self.last_session_by_task
                    .get(&task_id)
                    .copied()
                    .or(task.config.last_session_id)
            } else {
                None
            };

            let request_id = Uuid::new_v4();
            new_pending.push((
                request_id,
                PendingLaunch {
                    task_fields: Some(task.config.fields.clone()),
                    kind: PendingLaunchKind::ScheduledTask { task_id },
                    last_session_id,
                    prompt: task.config.fields.prompt.clone(),
                },
            ));
            to_fire.push(TaskToFire {
                request_id,
                config: task.config.clone(),
            });

            info!(
                "Firing task '{}' ({}) [{}{}]",
                task.config.fields.name,
                task_id,
                task.config.fields.session_mode,
                match last_session_id {
                    Some(id) => format!(", resuming {id}"),
                    None => String::new(),
                }
            );
        }

        for (request_id, launch) in new_pending {
            self.pending_launches.insert(request_id, launch);
        }
        self.pending_prompts.extend(new_prompts);

        to_fire
    }

    pub fn register_continuation_launch(&mut self, continuation: &ReadyContinuation) -> Uuid {
        let request_id = if self.durable_launch_epoch.is_some() {
            continuation.id
        } else {
            Uuid::new_v4()
        };
        self.pending_launches.insert(
            request_id,
            PendingLaunch {
                task_fields: None,
                kind: PendingLaunchKind::Continuation {
                    continuation_id: continuation.id,
                    session_id: continuation.session_id,
                    prompt: continuation.prompt.clone(),
                },
                last_session_id: Some(continuation.session_id),
                prompt: continuation.prompt.clone(),
            },
        );
        request_id
    }

    pub fn set_durable_launch_epoch(&mut self, epoch: Option<Uuid>) {
        self.durable_launch_epoch = epoch;
    }

    pub fn durable_launch_epoch(&self) -> Option<Uuid> {
        self.durable_launch_epoch
    }

    pub fn durable_launch_result(&self, id: Uuid) -> Option<shared::LauncherToServer> {
        self.durable_launch_results.get(&id).cloned()
    }

    pub fn remember_durable_launch_result(&mut self, id: Uuid, result: shared::LauncherToServer) {
        self.durable_launch_results.insert(id, result);
    }

    pub fn retire_durable_launch(&mut self, id: Uuid) {
        self.durable_launch_results.remove(&id);
        self.pending_launches.remove(&id);
    }

    /// Check if a request_id corresponds to a scheduler-owned launch.
    pub fn get_pending_launch_info(&self, request_id: &Uuid) -> Option<PendingLaunchInfo> {
        self.pending_launches
            .get(request_id)
            .map(|p| PendingLaunchInfo {
                last_session_id: p.last_session_id,
                kind: p.kind.clone(),
            })
    }

    /// Called after a scheduler-owned session is spawned successfully.
    pub fn on_session_spawned(
        &mut self,
        request_id: Uuid,
        session_id: Uuid,
    ) -> Option<PendingLaunchKind> {
        if let Some(pending) = self.pending_launches.remove(&request_id) {
            let kind = pending.kind;
            let PendingLaunchKind::ScheduledTask { task_id } = kind else {
                return Some(kind);
            };
            // Remember the session this task just launched so a later
            // continue-mode firing (within this connection) resumes it.
            self.last_session_by_task.insert(task_id, session_id);
            let Some(task_fields) = pending.task_fields else {
                return Some(kind);
            };
            self.pending_prompts.push(PendingPrompt {
                task_fields,
                session_id,
                task_id,
                prompt: pending.prompt,
                send_at: Instant::now() + PROMPT_DELAY,
            });

            let max_minutes = self
                .tasks
                .iter()
                .find(|t| t.config.id == task_id)
                .map(|t| t.config.fields.max_runtime_minutes)
                .unwrap_or(30);

            self.running.insert(
                session_id,
                RunningInfo {
                    task_id,
                    started_at: Instant::now(),
                    max_runtime: Duration::from_secs(max_minutes as u64 * 60),
                    timed_out: false,
                    run_id: Uuid::new_v4(),
                    terminal: None,
                },
            );
            Some(PendingLaunchKind::ScheduledTask { task_id })
        } else {
            None
        }
    }

    /// Remove a pending launch that failed.
    pub fn clear_pending_launch(&mut self, request_id: &Uuid) {
        self.pending_launches.remove(request_id);
    }

    /// Return prompts that are ready to send. Removes them from the queue.
    /// Retains original task fields so reconnect reconciliation can reject edits.
    pub fn ready_prompts(&mut self) -> Vec<PendingPrompt> {
        let now = Instant::now();
        let mut ready = Vec::new();
        let mut pending = Vec::new();
        for prompt in self.pending_prompts.drain(..) {
            if prompt.send_at <= now {
                ready.push(prompt);
            } else {
                pending.push(prompt);
            }
        }
        self.pending_prompts = pending;
        ready
    }

    /// Called when a session exits. Returns RunningInfo if it was a scheduled session.
    pub fn on_session_exited(&mut self, session_id: &Uuid) -> Option<RunningInfo> {
        self.pending_prompts.retain(|p| p.session_id != *session_id);
        self.running.remove(session_id)
    }

    pub fn run_id(&self, session_id: &Uuid) -> Option<Uuid> {
        self.running.get(session_id).map(|run| run.run_id)
    }

    pub fn is_current_run(&self, session_id: &Uuid, run_id: Uuid) -> bool {
        self.running
            .get(session_id)
            .is_some_and(|run| run.run_id == run_id && !run.timed_out && run.terminal.is_none())
    }

    pub fn mark_terminal(&mut self, session_id: &Uuid, is_error: bool, turns: u32) {
        if let Some(run) = self.running.get_mut(session_id) {
            run.terminal = Some((is_error, turns));
        }
    }

    /// Mark a timeout only after a stop was requested of a live process.
    pub fn mark_timed_out(&mut self, session_id: &Uuid) {
        if let Some(run) = self.running.get_mut(session_id) {
            run.timed_out = true;
        }
    }

    /// Return session_ids that have exceeded their max runtime.
    pub fn timed_out_sessions(&self) -> Vec<Uuid> {
        self.running
            .iter()
            .filter(|(_, info)| {
                !info.timed_out
                    && info.terminal.is_none()
                    && info.started_at.elapsed() >= info.max_runtime
            })
            .map(|(session_id, info)| {
                warn!(
                    "Scheduled session {} (task {}) exceeded max runtime of {}m",
                    session_id,
                    info.task_id,
                    info.max_runtime.as_secs() / 60
                );
                *session_id
            })
            .collect()
    }
}

fn compute_next_fire(cron_expr: &str, timezone: &str) -> Option<DateTime<Utc>> {
    let cron = match croner::Cron::from_str(cron_expr) {
        Ok(c) => c,
        Err(e) => {
            error!("Invalid cron expression '{}': {}", cron_expr, e);
            return None;
        }
    };

    // Canonicalize common abbreviations (PST/EST/…) to IANA names first;
    // chrono_tz only accepts IANA. Unknown values pass through and fail the
    // parse below, falling back to UTC. See issue #1064.
    let canonical = shared::timezone::canonicalize_timezone(timezone);
    let tz: chrono_tz::Tz = match canonical.parse() {
        Ok(t) => t,
        Err(_) => {
            error!(
                "Unrecognized timezone '{}' (resolved '{}'), falling back to UTC",
                timezone, canonical
            );
            chrono_tz::UTC
        }
    };

    let now = Utc::now().with_timezone(&tz);
    match cron.find_next_occurrence(&now, false) {
        Ok(next) => Some(next.with_timezone(&Utc)),
        Err(e) => {
            error!(
                "Failed to compute next fire time for '{}': {}",
                cron_expr, e
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::AgentType;

    fn make_task(name: &str, cron: &str) -> ScheduledTaskConfig {
        ScheduledTaskConfig {
            id: Uuid::new_v4(),
            fields: shared::ScheduledTaskFields {
                name: name.to_string(),
                cron_expression: cron.to_string(),
                timezone: "UTC".to_string(),
                launch: shared::LaunchSpec {
                    working_directory: "/tmp".to_string(),
                    session_name: None,
                    claude_args: vec![],
                    agent_type: AgentType::Claude,
                    worktree: shared::WorktreeMode::None,
                },
                prompt: "test prompt".to_string(),
                max_runtime_minutes: 30,
                session_mode: shared::SessionMode::Fresh,
            },
            enabled: true,
            last_session_id: None,
        }
    }

    /// Force a task's `next_fire` into the past so `fire_due_tasks()` sees it due.
    fn make_due(scheduler: &mut Scheduler) {
        scheduler.tasks[0].next_fire = Some(Utc::now() - chrono::Duration::seconds(1));
    }

    #[test]
    fn run_now_fires_once_without_moving_the_cron_deadline() {
        let task = make_task("manual", "0 12 * * *");
        let id = task.id;
        let mut scheduler = Scheduler::new();
        scheduler.update_tasks(vec![task]);
        let next = scheduler.tasks[0].next_fire;

        scheduler.request_run(id);
        scheduler.request_run(id);
        assert_eq!(scheduler.next_fire_duration(), Some(Duration::ZERO));
        let firing = scheduler.fire_due_tasks();
        assert_eq!(firing.len(), 1);
        assert_eq!(firing[0].config.id, id);
        assert_eq!(scheduler.tasks[0].next_fire, next);

        scheduler.request_run(id);
        assert!(
            scheduler.fire_due_tasks().is_empty(),
            "a launch is already pending"
        );
        assert_eq!(scheduler.tasks[0].next_fire, next);
    }

    #[test]
    fn an_immediate_request_and_due_cron_tick_share_one_firing() {
        let task = make_task("manual", "0 12 * * *");
        let id = task.id;
        let mut scheduler = Scheduler::new();
        scheduler.update_tasks(vec![task]);
        make_due(&mut scheduler);
        scheduler.request_run(id);

        assert_eq!(scheduler.fire_due_tasks().len(), 1);
        assert!(scheduler.tasks[0].next_fire.unwrap() > Utc::now());
        assert!(scheduler.fire_due_tasks().is_empty());
    }

    #[test]
    fn update_tasks_computes_next_fire() {
        let mut scheduler = Scheduler::new();
        let task = make_task("test", "0 3 * * *");
        scheduler.update_tasks(vec![task]);
        assert_eq!(scheduler.tasks.len(), 1);
        assert!(scheduler.tasks[0].next_fire.is_some());
    }

    #[test]
    fn disabled_task_has_no_next_fire() {
        let mut scheduler = Scheduler::new();
        let mut task = make_task("test", "0 3 * * *");
        task.enabled = false;
        scheduler.update_tasks(vec![task]);
        assert_eq!(scheduler.tasks.len(), 1);
        assert!(scheduler.tasks[0].next_fire.is_none());
    }

    #[test]
    fn resync_running_task_keeps_schedule_after_session_exits() {
        for mode in [shared::SessionMode::Fresh, shared::SessionMode::Continue] {
            let mut scheduler = Scheduler::new();
            let mut task = make_task("resync", "* * * * *");
            task.fields.session_mode = mode;
            scheduler.update_tasks(vec![task.clone()]);
            make_due(&mut scheduler);
            let first = scheduler.fire_due_tasks();
            let session_id = Uuid::new_v4();
            scheduler.on_session_spawned(first[0].request_id, session_id);

            // Backend reconnects while the scheduled session is still alive.
            scheduler.update_tasks(vec![task]);
            assert!(scheduler.next_fire_duration().is_some());
            assert!(scheduler.running.contains_key(&session_id));
            assert!(scheduler.on_session_exited(&session_id).is_some());
            assert!(scheduler.next_fire_duration().is_some());
            make_due(&mut scheduler);
            let next = scheduler.fire_due_tasks();
            assert_eq!(next.len(), 1);
            let info = scheduler
                .get_pending_launch_info(&next[0].request_id)
                .unwrap();
            assert_eq!(
                info.last_session_id,
                if mode == shared::SessionMode::Continue {
                    Some(session_id)
                } else {
                    None
                }
            );
        }
    }

    #[test]
    fn resync_running_task_preserves_overlap_policy() {
        for mode in [shared::SessionMode::Fresh, shared::SessionMode::Continue] {
            let mut scheduler = Scheduler::new();
            let mut task = make_task("resync", "* * * * *");
            task.fields.session_mode = mode;
            scheduler.update_tasks(vec![task.clone()]);
            make_due(&mut scheduler);
            let first = scheduler.fire_due_tasks();
            let session_id = Uuid::new_v4();
            scheduler.on_session_spawned(first[0].request_id, session_id);
            scheduler.pending_prompts.clear();
            scheduler.update_tasks(vec![task.clone()]);
            make_due(&mut scheduler);
            assert!(scheduler.fire_due_tasks().is_empty());
            let prompts = scheduler.ready_prompts();
            assert_eq!(
                prompts.len(),
                usize::from(mode == shared::SessionMode::Continue)
            );
            if let Some(prompt) = prompts.first() {
                assert_eq!(prompt.session_id, session_id);
            }
            assert!(scheduler.next_fire_duration().is_some());

            task.enabled = false;
            scheduler.update_tasks(vec![task]);
            scheduler.on_session_exited(&session_id);
            assert!(scheduler.next_fire_duration().is_none());
            assert!(scheduler.fire_due_tasks().is_empty());
        }
    }

    #[test]
    fn next_fire_duration_returns_none_when_empty() {
        let scheduler = Scheduler::new();
        assert!(scheduler.next_fire_duration().is_none());
    }

    #[test]
    fn compute_next_fire_with_utc() {
        let result = compute_next_fire("* * * * *", "UTC");
        assert!(result.is_some());
        assert!(result.unwrap() > Utc::now());
    }

    #[test]
    fn compute_next_fire_with_timezone() {
        let result = compute_next_fire("0 3 * * *", "America/New_York");
        assert!(result.is_some());
    }

    #[test]
    fn compute_next_fire_invalid_cron() {
        let result = compute_next_fire("invalid", "UTC");
        assert!(result.is_none());
    }

    #[test]
    fn compute_next_fire_invalid_timezone_falls_back_to_utc() {
        let result = compute_next_fire("0 3 * * *", "Invalid/Timezone");
        assert!(result.is_some());
    }

    #[test]
    fn compute_next_fire_accepts_abbreviation() {
        // "PST" used to silently fall back to UTC (issue #1064); it must now
        // resolve to the same instant as its IANA equivalent.
        let abbrev = compute_next_fire("0 3 * * *", "PST");
        let iana = compute_next_fire("0 3 * * *", "America/Los_Angeles");
        assert!(abbrev.is_some());
        // Compare at second granularity: croner carries the sub-second fraction
        // of each call's `Utc::now()` into the result, so the two instants differ
        // by microseconds even though they resolve to the same scheduled second.
        assert_eq!(abbrev.map(|d| d.timestamp()), iana.map(|d| d.timestamp()));
    }

    #[test]
    fn overlap_policy_skips_running_task() {
        let mut scheduler = Scheduler::new();
        let task = make_task("test", "* * * * *"); // fires every minute
        let task_id = task.id;
        scheduler.update_tasks(vec![task]);

        // Force next_fire into the past so the task would be due
        scheduler.tasks[0].next_fire = Some(Utc::now() - chrono::Duration::seconds(1));

        // Simulate a running session for this task
        scheduler.running.insert(
            Uuid::new_v4(),
            RunningInfo {
                task_id,
                started_at: Instant::now(),
                max_runtime: Duration::from_secs(1800),
                timed_out: false,
                run_id: Uuid::new_v4(),
                terminal: None,
            },
        );

        // Should not fire — overlap policy: skip
        let fired = scheduler.fire_due_tasks();
        assert!(fired.is_empty());
    }

    #[test]
    fn pending_prompt_lifecycle() {
        let mut scheduler = Scheduler::new();
        let task = make_task("test", "* * * * *");
        let task_id = task.id;
        scheduler.update_tasks(vec![task]);

        // Force next_fire into the past so fire_due_tasks() finds it due
        scheduler.tasks[0].next_fire = Some(Utc::now() - chrono::Duration::seconds(1));

        // Simulate firing and spawning
        let to_fire = scheduler.fire_due_tasks();
        assert!(!to_fire.is_empty());
        let request_id = to_fire[0].request_id;

        let session_id = Uuid::new_v4();
        scheduler.on_session_spawned(request_id, session_id);

        // Prompt not ready yet (PROMPT_DELAY hasn't elapsed)
        assert!(scheduler.ready_prompts().is_empty());
        assert!(scheduler.next_prompt_duration().is_some());

        // Verify running session is tracked
        assert!(scheduler.running.contains_key(&session_id));
        assert_eq!(scheduler.running[&session_id].task_id, task_id);
    }

    #[test]
    fn fresh_mode_fires_without_resume() {
        let mut scheduler = Scheduler::new();
        let task = make_task("test", "* * * * *"); // Fresh by default
        scheduler.update_tasks(vec![task]);
        make_due(&mut scheduler);

        let fired = scheduler.fire_due_tasks();
        assert_eq!(fired.len(), 1);
        let info = scheduler
            .get_pending_launch_info(&fired[0].request_id)
            .unwrap();
        // Fresh mode never resumes — a brand-new session each run.
        assert_eq!(info.last_session_id, None);
    }

    #[test]
    fn continue_mode_first_run_launches_fresh() {
        let mut scheduler = Scheduler::new();
        let mut task = make_task("test", "* * * * *");
        task.fields.session_mode = shared::SessionMode::Continue;
        scheduler.update_tasks(vec![task]);
        make_due(&mut scheduler);

        let fired = scheduler.fire_due_tasks();
        assert_eq!(fired.len(), 1);
        let info = scheduler
            .get_pending_launch_info(&fired[0].request_id)
            .unwrap();
        // No prior session → first run is fresh.
        assert_eq!(info.last_session_id, None);
    }

    #[test]
    fn continue_mode_dead_session_relaunches_with_resume() {
        let mut scheduler = Scheduler::new();
        let mut task = make_task("test", "* * * * *");
        task.fields.session_mode = shared::SessionMode::Continue;
        scheduler.update_tasks(vec![task]);

        // First run: fires fresh, spawns S1, then S1 exits.
        make_due(&mut scheduler);
        let first = scheduler.fire_due_tasks();
        assert_eq!(first.len(), 1);
        let s1 = Uuid::new_v4();
        scheduler.on_session_spawned(first[0].request_id, s1);
        assert!(scheduler.on_session_exited(&s1).is_some());

        // Second run: prior session is dead → relaunch resuming S1.
        make_due(&mut scheduler);
        let second = scheduler.fire_due_tasks();
        assert_eq!(second.len(), 1);
        let info = scheduler
            .get_pending_launch_info(&second[0].request_id)
            .unwrap();
        assert_eq!(info.last_session_id, Some(s1));
    }

    #[test]
    fn continue_mode_active_session_injects_instead_of_launching() {
        let mut scheduler = Scheduler::new();
        let mut task = make_task("test", "* * * * *");
        task.fields.session_mode = shared::SessionMode::Continue;
        let task_id = task.id;
        scheduler.update_tasks(vec![task]);

        // First run spawns S1 and leaves it running.
        make_due(&mut scheduler);
        let first = scheduler.fire_due_tasks();
        let s1 = Uuid::new_v4();
        scheduler.on_session_spawned(first[0].request_id, s1);

        // Second run while S1 is still active: no new launch, prompt injected.
        make_due(&mut scheduler);
        let second = scheduler.fire_due_tasks();
        assert!(second.is_empty(), "must not launch a second session");

        let ready = scheduler.ready_prompts();
        assert!(
            ready
                .iter()
                .any(|p| p.session_id == s1 && p.task_id == task_id),
            "prompt should be queued for the active session"
        );
    }

    #[test]
    fn delayed_prompt_keeps_original_fields_after_task_edit() {
        let mut scheduler = Scheduler::new();
        let original = make_task("original", "* * * * *");
        scheduler.update_tasks(vec![original.clone()]);
        make_due(&mut scheduler);
        let launch = scheduler.fire_due_tasks().remove(0);
        let mut edited = original.clone();
        edited.fields.prompt = "replacement".into();
        scheduler.update_tasks(vec![edited]);
        scheduler.on_session_spawned(launch.request_id, Uuid::new_v4());
        scheduler.pending_prompts[0].send_at = Instant::now();
        let prompt = scheduler.ready_prompts().remove(0);
        assert_eq!(prompt.task_fields, original.fields);
        assert_eq!(prompt.prompt, original.fields.prompt);
    }

    #[test]
    fn reconnect_snapshot_does_not_reclaim_already_dispatched_continuation() {
        let mut scheduler = Scheduler::new();
        let due = continuation(Utc::now() - chrono::Duration::seconds(600));
        scheduler.update_continuations(vec![due.clone()]);
        assert_eq!(scheduler.ready_continuations().len(), 1);
        // This sync can have been queued before our injection reached the hub.
        scheduler.update_continuations(vec![due.clone()]);
        assert!(scheduler.ready_continuations().is_empty());
        assert_eq!(scheduler.claimed_continuations.len(), 1);
        // Only the hub removing the pending ID retires the claim.
        scheduler.update_continuations(vec![]);
        assert!(scheduler.claimed_continuations.is_empty());
    }

    #[test]
    fn reconnect_reclaims_an_unacknowledged_durable_continuation() {
        let mut scheduler = Scheduler::new();
        let due = continuation(Utc::now() - chrono::Duration::minutes(10));
        scheduler.reconnect_continuations(true);
        scheduler.update_continuations(vec![due.clone()]);
        assert_eq!(scheduler.ready_continuations().len(), 1);
        assert!(scheduler.uses_continuation_receipt(due.id));

        scheduler.update_continuations(vec![due.clone()]);
        assert!(scheduler.ready_continuations().is_empty());

        scheduler.reconnect_continuations(true);
        scheduler.update_continuations(vec![due.clone()]);
        assert_eq!(scheduler.ready_continuations().len(), 1);
        assert!(scheduler.uses_continuation_receipt(due.id));
        scheduler.received_continuation_receipt(due.id);
        assert!(!scheduler.awaiting_continuation_receipts.contains(&due.id));
    }

    fn continuation(reset_at: DateTime<Utc>) -> ContinuationConfig {
        continuation_with_reason(reset_at, shared::CONTINUATION_REASON_LIMIT)
    }

    fn continuation_with_reason(reset_at: DateTime<Utc>, reason: &str) -> ContinuationConfig {
        ContinuationConfig {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            reset_at: reset_at.to_rfc3339(),
            prompt: "continue".to_string(),
            working_directory: Some("/home/test/project".to_string()),
            session_name: Some("project".to_string()),
            claude_args: vec!["--model".to_string(), "sonnet".to_string()],
            agent_type: shared::AgentType::Claude,
            reason: reason.to_string(),
        }
    }

    #[test]
    fn overloaded_continuation_fires_at_reset_with_no_skew() {
        let mut scheduler = Scheduler::new();
        // reset_at is "now": a limit continuation would wait the skew, but an
        // overload retry must be due immediately.
        let due = continuation_with_reason(Utc::now(), shared::CONTINUATION_REASON_OVERLOADED);
        let id = due.id;
        scheduler.update_continuations(vec![due]);
        let ready = scheduler.ready_continuations();
        assert_eq!(ready.len(), 1, "overloaded continuation should fire now");
        assert_eq!(ready[0].id, id);
    }

    #[test]
    fn limit_continuation_still_waits_skew_at_reset() {
        let mut scheduler = Scheduler::new();
        // Same "now" reset_at, but a limit continuation must NOT be due yet.
        scheduler.update_continuations(vec![continuation_with_reason(
            Utc::now(),
            shared::CONTINUATION_REASON_LIMIT,
        )]);
        assert!(scheduler.ready_continuations().is_empty());
        assert!(scheduler.next_continuation_duration() > Some(Duration::ZERO));
    }

    #[test]
    fn continuation_waits_two_minutes_after_reset() {
        let mut scheduler = Scheduler::new();
        scheduler.update_continuations(vec![continuation(
            Utc::now() - chrono::Duration::seconds(CONTINUATION_RESET_SKEW_SECS - 1),
        )]);

        assert!(scheduler.ready_continuations().is_empty());
        assert!(
            scheduler.next_continuation_duration() > Some(Duration::ZERO),
            "continuation should not be due until two minutes after reset_at"
        );
    }

    #[test]
    fn continuation_is_ready_after_two_minute_skew() {
        let mut scheduler = Scheduler::new();
        let due =
            continuation(Utc::now() - chrono::Duration::seconds(CONTINUATION_RESET_SKEW_SECS + 1));
        let continuation_id = due.id;
        scheduler.update_continuations(vec![due]);

        let ready = scheduler.ready_continuations();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, continuation_id);
        assert!(scheduler.next_continuation_duration().is_none());
    }

    #[test]
    fn continuation_relaunch_tracks_prompt_for_same_session() {
        let mut scheduler = Scheduler::new();
        let due =
            continuation(Utc::now() - chrono::Duration::seconds(CONTINUATION_RESET_SKEW_SECS + 1));
        let continuation_id = due.id;
        let session_id = due.session_id;
        scheduler.update_continuations(vec![due]);

        let ready = scheduler.ready_continuations();
        assert_eq!(ready.len(), 1);
        assert_eq!(
            ready[0].working_directory.as_deref(),
            Some("/home/test/project")
        );
        let request_id = scheduler.register_continuation_launch(&ready[0]);

        let launch = scheduler.get_pending_launch_info(&request_id).unwrap();
        assert_eq!(launch.last_session_id, Some(session_id));
        assert_eq!(
            launch.kind,
            PendingLaunchKind::Continuation {
                continuation_id,
                session_id,
                prompt: "continue".to_string(),
            }
        );
        assert_eq!(
            scheduler.on_session_spawned(request_id, session_id),
            Some(PendingLaunchKind::Continuation {
                continuation_id,
                session_id,
                prompt: "continue".to_string(),
            })
        );
    }

    #[test]
    fn session_exit_clears_running_state() {
        let mut scheduler = Scheduler::new();
        let session_id = Uuid::new_v4();
        let task_id = Uuid::new_v4();
        scheduler.running.insert(
            session_id,
            RunningInfo {
                task_id,
                started_at: Instant::now(),
                max_runtime: Duration::from_secs(1800),
                timed_out: false,
                run_id: Uuid::new_v4(),
                terminal: None,
            },
        );

        let run_id = scheduler.run_id(&session_id).unwrap();
        assert!(scheduler.is_current_run(&session_id, run_id));
        assert!(!scheduler.is_current_run(&session_id, Uuid::new_v4()));
        scheduler.mark_timed_out(&session_id);
        assert!(!scheduler.is_current_run(&session_id, run_id));

        let info = scheduler.on_session_exited(&session_id);
        assert!(info.is_some());
        assert_eq!(info.unwrap().task_id, task_id);
        assert!(!scheduler.running.contains_key(&session_id));
    }
}
