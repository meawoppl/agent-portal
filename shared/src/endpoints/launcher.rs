use serde::{Deserialize, Serialize};
use uuid::Uuid;
use ws_bridge::WsEndpoint;

use super::types::{ContinuationConfig, ScheduledTaskConfig};
use crate::{
    AgentInstall, AgentLoginOutcome, AgentType, DirectoryEntry, LoginInteraction, LoginPresentable,
};

/// Proxy-authored correlation on a scheduled session's visible input echo.
/// The hub strips it before storing or publishing the transcript.
pub const SCHEDULED_INPUT_SEQUENCE: &str = "portal_scheduled_input_seq";
pub const CLAUDE_RESULT_WILL_RETRY: &str = "portal_result_will_retry";

/// Terminal application result of a scheduler launch with a durable ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DurableLaunchResult {
    Spawned { session_id: Uuid },
    Failed,
    Retry,
}

/// Whether a continuation's logical input is durable on the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LauncherInputReceipt {
    Applied { input_seq: i64 },
    Rejected,
    Retry,
}

pub struct LauncherEndpoint;

impl WsEndpoint for LauncherEndpoint {
    const PATH: &'static str = "/ws/launcher";
    type ServerMsg = ServerToLauncher;
    type ClientMsg = LauncherToServer;
}

/// Why a proxy session task ended, as classified by the launcher. Lets the
/// backend distinguish a healthy run that finished from an instant crash loop
/// (which it throttles with launch backoff) without guessing from the exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionExitReason {
    /// Ran for a healthy duration then exited. Resets launch backoff.
    #[default]
    Completed,
    /// Registered but exited almost immediately — a likely crash loop. The
    /// backend bumps `launch_failure_count` so reconcile backs off.
    CrashedEarly,
    /// A `--resume` whose local conversation was gone; rotated to a fresh
    /// session. Also throttled, since it tends to recur until cleaned up.
    ResumeTargetMissing,
    /// Backend rejected registration (revoked/expired token). Relaunched with a
    /// fresh token; not a failure to back off.
    RegistrationRejected,
    /// Stopped by the user / cancellation. Not a failure.
    Stopped,
    /// Errored (spawn or runtime). Neutral for backoff.
    Error,
}

/// Messages the launcher sends to the backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum LauncherToServer {
    SessionPluginsResult {
        request_id: Uuid,
        result: Result<crate::api::PluginInventoryResponse, String>,
    },
    PluginResult {
        request_id: Uuid,
        result: Box<Result<crate::api::PluginResponse, String>>,
    },
    /// Register a launcher daemon
    LauncherRegister {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_epoch: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol_version: Option<u32>,
        launcher_id: Uuid,
        launcher_name: String,
        auth_token: Option<String>,
        hostname: String,
        #[serde(default)]
        version: Option<String>,
        /// Working directory where the launcher process is running
        #[serde(default)]
        working_directory: Option<String>,
        /// Additive feature flags supported by this launcher binary.
        #[serde(default)]
        capabilities: Vec<String>,
    },

    /// Result of a launch request
    LaunchSessionResult {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        durable: bool,
        request_id: Uuid,
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Launcher heartbeat with running process summary
    LauncherHeartbeat {
        launcher_id: Uuid,
        running_sessions: Vec<Uuid>,
        uptime_secs: u64,
        /// Resource reading of the launcher and its host. `None` from
        /// launchers that predate the services monitor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<crate::SystemSample>,
    },

    /// Resource reading between heartbeats. Only sent to backends that
    /// advertise [`crate::SERVER_CAPABILITY_SYSTEM_STATS`] in the register
    /// ack, so an older backend never sees an undecodable frame.
    SystemStats {
        launcher_id: Uuid,
        sample: crate::SystemSample,
    },

    /// Log output from a proxy process
    ProxyLog {
        session_id: Uuid,
        level: String,
        message: String,
        timestamp: String,
    },

    /// A proxy process exited
    SessionExited {
        session_id: Uuid,
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scheduled_run_id: Option<Uuid>,
        /// Why the session ended, so the backend can throttle crash loops.
        /// `#[serde(default)]` keeps older launchers (no `reason`) deserializing
        /// as `Completed` (the neutral default).
        #[serde(default)]
        reason: SessionExitReason,
    },

    /// Native sessions on this launcher; owner-gated by the backend.
    ExternalSessionsResult {
        request_id: Uuid,
        result: Result<crate::api::ExternalSessionList, String>,
    },
    CheckHistoryRestoreResult {
        request_id: Uuid,
        result: Result<String, String>,
    },
    PrepareSessionImportResult {
        request_id: Uuid,
        result: Result<crate::api::PreparedSessionImport, String>,
    },
    /// The archived session's native conversation is bound to the new
    /// session id, or why it could not be.
    PrepareSessionRestoreResult {
        request_id: Uuid,
        result: Result<(), String>,
    },

    /// Directory listing response
    ListDirectoriesResult {
        request_id: Uuid,
        #[serde(default)]
        entries: Vec<DirectoryEntry>,
        error: Option<String>,
        #[serde(default)]
        resolved_path: Option<String>,
    },

    /// Reply to `Summarize`: the model's text, or why the call failed.
    SummarizeResult {
        request_id: Uuid,
        result: Result<String, String>,
    },

    /// Reply to `StartAgentLogin`: either what the user must act on
    /// (`presentable` + `interaction`) or why the flow couldn't start
    /// (`error`). Exactly one of `{presentable, error}` is set.
    AgentLoginStartResult {
        request_id: Uuid,
        flow_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        presentable: Option<LoginPresentable>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interaction: Option<LoginInteraction>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Reply to `SubmitAgentLoginCode` / `PollAgentLogin`: the flow's outcome,
    /// possibly still pending (`outcome.done == false`).
    AgentLoginOutcomeResult {
        request_id: Uuid,
        outcome: AgentLoginOutcome,
    },

    /// On-demand agent install probe result. The launcher re-runs the
    /// `which` + `--version` scan and sends back the fresh capabilities.
    ProbeAgentsResult {
        request_id: Uuid,
        #[serde(default)]
        agents: Vec<AgentInstall>,
    },

    /// Reply to `InstallAgent`: whether the install command exited cleanly, plus
    /// the CLI's own output tail on failure. The frontend re-probes on success.
    InstallAgentResult {
        request_id: Uuid,
        success: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },

    /// Request the backend to mint a token and launch a session
    RequestLaunch {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        durable: bool,
        request_id: Uuid,
        working_directory: String,
        #[serde(default)]
        session_name: Option<String>,
        #[serde(default)]
        claude_args: Vec<String>,
        #[serde(default)]
        agent_type: AgentType,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scheduled_task_id: Option<Uuid>,
        /// Existing session this launch would resume, if this is a restart of
        /// a launcher-persisted session. The backend uses this to suppress
        /// auto-resume when the session is paused server-side.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_session_id: Option<Uuid>,
        /// One-shot limit continuation this launch should satisfy. Only set
        /// when the launcher is relaunching an exited session to deliver a
        /// scheduled continuation prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "crate::WorktreeMode::is_none")]
        worktree: crate::WorktreeMode,
    },

    /// Inject input into a session on behalf of the scheduler
    InjectInput {
        session_id: Uuid,
        content: String,
        /// One identity for the scheduled process, including overlapping ticks
        /// injected into an existing continue-mode run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scheduled_run_id: Option<Uuid>,
    },

    /// Queue one specific firing within a scheduled process.
    ApplyScheduledInput {
        operation_id: Uuid,
        run_id: Uuid,
        session_id: Uuid,
        content: String,
    },

    /// Apply one scheduled continuation using its stored prompt and identity.
    ApplyContinuation {
        continuation_id: Uuid,
        session_id: Uuid,
    },

    /// A one-shot hard-limit continuation was injected into the still-running
    /// local session.
    ContinuationFired {
        continuation_id: Uuid,
        session_id: Uuid,
    },

    /// A one-shot hard-limit continuation reached its reset time, but the
    /// original local session process was no longer running.
    ContinuationDropped {
        continuation_id: Uuid,
        session_id: Uuid,
        reason: String,
    },

    /// Report the scheduled process start. Its run ID stays the same across
    /// overlapping firings injected into that process.
    ScheduledRunStarted {
        task_id: Uuid,
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<Uuid>,
    },

    /// Report that a scheduled task run has completed. `outcome` and `turns`
    /// are optional so older launchers still parse; without an
    /// outcome the backend records what it can prove and otherwise `Unknown`.
    /// When supplied, the run ID identifies the exact run to close.
    ScheduledRunCompleted {
        task_id: Uuid,
        session_id: Uuid,
        exit_code: Option<i32>,
        duration_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<crate::api::ScheduledRunOutcome>,
        /// Agent turns the run completed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turns: Option<u32>,
    },

    /// Acknowledge that a live launcher persisted a refreshed auth token.
    ///
    /// Additive for #1237 part 2. The backend keeps the previous token valid
    /// until this ack, then shortens it to a small reconnect-race grace window.
    TokenRefreshAck,
}

/// Why a launcher registration was rejected with `fatal: true`. Machine-
/// readable so the launcher can pick a recovery strategy without string-
/// matching `error` (issue #1237): auth failures park with an
/// `agent-portal login` hint and a slow self-healing retry; the rest park
/// with their own message. Additive — old backends omit it (launcher falls
/// back to a string heuristic), old launchers ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LauncherRejectReason {
    /// Missing, invalid, expired, or revoked auth token.
    AuthFailed,
    /// The user is at their launcher limit.
    TooManyLaunchers,
    /// Another launcher with the same (user, hostname) is already connected.
    DuplicateLauncher,
}

/// Messages the backend sends to the launcher.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerToLauncher {
    /// A committed terminal result drained this scheduled run's input.
    EndScheduledRun {
        session_id: Uuid,
        run_id: Uuid,
        is_error: bool,
        turns: u32,
    },
    /// Inventory or update the installed plugin skills selected for one session.
    SessionPlugins {
        request_id: Uuid,
        session_id: Uuid,
        working_directory: String,
        selection: Option<crate::api::PluginOverride>,
    },
    /// Run one named plugin action on this host (`plugins.manage.v1`).
    Plugin {
        request_id: Uuid,
        request: crate::api::PluginRequest,
    },
    /// Acknowledge launcher registration
    LauncherRegisterAck {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol_version: Option<u32>,
        success: bool,
        launcher_id: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// If true the launcher must not treat this as a transient failure.
        /// (Launchers ≥ 2.13.10 park with a slow retry instead of exiting —
        /// exiting under systemd `Restart=on-failure` was a 5s crash loop,
        /// issue #1237.)
        #[serde(default)]
        fatal: bool,
        /// What this backend accepts beyond the base protocol (see the
        /// `SERVER_CAPABILITY_*` constants). Absent from older backends.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
        /// Machine-readable rejection category when `fatal` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reject_reason: Option<LauncherRejectReason>,
    },

    LaunchOperationReceipt {
        request_id: Uuid,
        result: DurableLaunchResult,
    },

    /// Request to launch a new proxy instance
    LaunchSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_epoch: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_selection: Option<std::collections::BTreeMap<String, bool>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_restore: Option<Box<crate::api::HistoryRestoreLaunch>>,
        request_id: Uuid,
        user_id: Uuid,
        auth_token: String,
        working_directory: String,
        #[serde(default)]
        session_name: Option<String>,
        #[serde(default)]
        claude_args: Vec<String>,
        #[serde(default)]
        agent_type: AgentType,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scheduled_task_id: Option<Uuid>,
        /// Specific existing session to resume. When omitted, the launcher may
        /// use its local expected-session mapping for backwards compatibility.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_session_id: Option<Uuid>,
        /// Whether `resume_session_id` names an *existing* session to resume
        /// (`Some(true)`) or a freshly-assigned id for a *brand-new* session to
        /// create (`Some(false)`). Dialog launches set `Some(false)` so the
        /// launcher creates the session under the assigned id (`--session-id`)
        /// instead of trying to `--resume` a nonexistent transcript and
        /// rotating to a different id — the rotation silently changed the id the
        /// dashboard had already focused, dropping composer focus on every new
        /// session (#1405). Absent (`None`, older backend) → the launcher falls
        /// back to the historical `resume_session_id.is_some()` behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<bool>,
        /// When true, the launcher creates a git worktree from the repository
        /// that contains `working_directory` and runs the session there.
        /// Additive/opt-in: older launchers ignore it via `#[serde(default)]`.
        #[serde(default)]
        create_worktree: bool,
        /// Optional branch name for the worktree. When omitted, the launcher
        /// derives a timestamped default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_branch: Option<String>,
        /// Place the worktree under the launcher-owned scratch root and make
        /// it eligible for guarded cleanup after the session exits.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        scratch_worktree: bool,
        /// Source portal session whose local agent state should seed this
        /// brand-new session. Additive and first-spawn-only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_from_session_id: Option<Uuid>,
        /// Codex-only optional native turn id. Claude ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_point_turn_id: Option<String>,
    },

    /// Request to stop a session and remove the launcher's persisted
    /// expected-session metadata.
    StopSession {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_directory: Option<String>,
    },

    /// Pause a running session without deleting the launcher's persisted
    /// expected-session metadata.
    PauseSession { session_id: Uuid },

    ListExternalSessions {
        request_id: Uuid,
        agent_type: AgentType,
        query: crate::api::ExternalSessionQuery,
    },
    CheckHistoryRestore {
        request_id: Uuid,
        agent_type: AgentType,
        working_directory: String,
        restore: crate::api::HistoryRestoreLaunch,
    },
    PrepareSessionImport {
        request_id: Uuid,
        agent_type: AgentType,
        session_id: Uuid,
        request: crate::api::ImportSessionRequest,
    },
    /// Restore an archived (deleted) session: check that its native agent
    /// conversation still exists on this launcher and bind it to the new
    /// `session_id`, so resuming the new session continues that conversation.
    PrepareSessionRestore {
        request_id: Uuid,
        agent_type: AgentType,
        source_session_id: Uuid,
        session_id: Uuid,
        working_directory: String,
    },

    /// Request directory listing
    ListDirectories { request_id: Uuid, path: String },

    /// Run one tool-less `claude -p` call with `model` on `prompt` and reply
    /// `SummarizeResult`. Sent only to launchers advertising
    /// `LAUNCHER_CAPABILITY_SUMMARIZE`; working groups use it for card
    /// summaries.
    Summarize {
        request_id: Uuid,
        model: String,
        prompt: String,
    },

    /// Ask the launcher to (re-)probe its agent CLIs. The launcher replies
    /// with `LauncherToServer::ProbeAgentsResult` carrying the fresh state.
    ProbeAgents { request_id: Uuid },

    /// Ask the launcher to install `agent_type`'s CLI (its
    /// `AgentType::install_command`). The launcher runs it and replies
    /// `InstallAgentResult`; the frontend re-probes on success.
    InstallAgent {
        request_id: Uuid,
        agent_type: AgentType,
    },

    /// Begin an interactive login for `agent_type` on this host. The launcher
    /// starts the agent's login flow, parks it under `flow_id`, and replies
    /// with `AgentLoginStartResult` carrying what the user must act on. The
    /// backend mints `flow_id`; subsequent `SubmitAgentLoginCode` /
    /// `PollAgentLogin` / `CancelAgentLogin` reference it (#agent-login).
    StartAgentLogin {
        request_id: Uuid,
        flow_id: Uuid,
        agent_type: AgentType,
    },

    /// Feed the code the provider showed back into a parked
    /// `LoginInteraction::SubmitCode` flow (claude). The launcher submits it and
    /// replies `AgentLoginOutcomeResult`.
    SubmitAgentLoginCode {
        request_id: Uuid,
        flow_id: Uuid,
        code: String,
    },

    /// Ask a parked `LoginInteraction::AwaitCompletion` flow (codex) for its
    /// current state. Replies `AgentLoginOutcomeResult` with `done=false` while
    /// still awaiting the user.
    PollAgentLogin { request_id: Uuid, flow_id: Uuid },

    /// Abandon a parked login flow (browser closed / navigated away). The
    /// launcher drops the flow, reaping any child process. Fire-and-forget.
    CancelAgentLogin { flow_id: Uuid },

    /// Server is shutting down
    ServerShutdown {
        reason: String,
        reconnect_delay_ms: u64,
    },

    /// Sync scheduled task definitions to the launcher
    ScheduleSync { tasks: Vec<ScheduledTaskConfig> },

    /// Request one extra firing without changing the recurring schedule.
    RunScheduledTask { task_id: Uuid },

    /// The queue commit for a scheduled firing, independent of process exit.
    ScheduledInputReceipt {
        operation_id: Uuid,
        receipt: LauncherInputReceipt,
    },

    /// Application receipt for the durable continuation input.
    ContinuationReceipt {
        continuation_id: Uuid,
        receipt: LauncherInputReceipt,
    },

    /// Sync one-shot hard-limit continuations to the launcher.
    ContinuationSync {
        continuations: Vec<ContinuationConfig>,
    },

    /// Tell the launcher to pull the latest release, install it, and restart
    /// the agent-portal service. Triggered from the dashboard Launchers panel.
    UpdateAndRestart,

    /// Tell the launcher to restart the agent-portal service *without* updating
    /// the binary — the same graceful restart as `UpdateAndRestart` minus the
    /// download/replace. Gated behind `LAUNCHER_CAPABILITY_RESTART` so the
    /// backend never sends this frame to a launcher too old to decode it.
    Restart,

    /// Ask a live launcher to persist a freshly rotated auth token.
    ///
    /// New launchers reply with `LauncherToServer::TokenRefreshAck` after the
    /// token is written to `launcher.json`. Older launchers may log a decode
    /// error and ignore this unknown frame; the old token remains valid.
    TokenRefresh { auth_token: String },

    /// Echo of a `LauncherToServer::LauncherHeartbeat`. Lets the launcher tell
    /// a live control socket from a half-open one: it sends heartbeats every
    /// `LAUNCHER_HEARTBEAT_INTERVAL_SECS` but, on a half-open socket, the sends
    /// succeed into a dead TCP connection and no ack ever comes back — so the
    /// launcher can force a reconnect (which re-mints tokens and re-establishes
    /// its sessions) instead of silently drifting them to `disconnected`
    /// (#1366). Gated behind `LAUNCHER_CAPABILITY_HEARTBEAT_ACK` so it's never
    /// sent to a launcher too old to decode it.
    LauncherHeartbeatAck,
}
