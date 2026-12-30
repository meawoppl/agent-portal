use crate::AgentType;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How a scheduled task treats the conversation across firings.
///
/// - `Fresh` (default): each firing launches a brand-new session/conversation,
///   the historical behavior. The prior run's session is auto-deleted on
///   completion.
/// - `Continue`: each firing continues the same conversation, accumulating
///   context across runs (a standup bot that remembers, a monitor that knows
///   what it said last time). The session is preserved between runs and resumed
///   via the agent's native mechanism (`claude --resume` / codex `thread/resume`).
///
/// Serializes lowercase and defaults to `Fresh` so older wire payloads that omit
/// the field keep today's behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    #[default]
    Fresh,
    Continue,
}

impl SessionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionMode::Fresh => "fresh",
            SessionMode::Continue => "continue",
        }
    }
}

impl std::fmt::Display for SessionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SessionMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fresh" => Ok(SessionMode::Fresh),
            "continue" => Ok(SessionMode::Continue),
            other => Err(format!("unknown session mode: {}", other)),
        }
    }
}

/// Cost and token usage information for a single session
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionCost {
    pub session_id: Uuid,
    pub total_cost_usd: f64,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub cache_creation_tokens: i64,
    #[serde(default)]
    pub cache_read_tokens: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Active,
    Inactive,
    Disconnected,
    Replaced,
}

impl SessionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionStatus::Active => "active",
            SessionStatus::Inactive => "inactive",
            SessionStatus::Disconnected => "disconnected",
            SessionStatus::Replaced => "replaced",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "inactive" => Some(Self::Inactive),
            "disconnected" => Some(Self::Disconnected),
            "replaced" => Some(Self::Replaced),
            _ => None,
        }
    }

    /// Returns true if this status is terminal and must never transition to
    /// another state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Replaced)
    }
}

/// Current user's role within a shared session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionRole {
    Owner,
    Editor,
    #[default]
    Viewer,
    #[serde(other)]
    Unknown,
}

impl SessionRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Viewer => "viewer",
            Self::Unknown => "unknown",
        }
    }

    pub fn can_mutate(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }

    pub fn can_manage_members(self) -> bool {
        matches!(self, Self::Owner)
    }

    pub fn is_assignable_member_role(self) -> bool {
        matches!(self, Self::Editor | Self::Viewer)
    }
}

impl std::fmt::Display for SessionRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SessionRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "owner" => Ok(Self::Owner),
            "editor" => Ok(Self::Editor),
            "viewer" => Ok(Self::Viewer),
            "unknown" => Ok(Self::Unknown),
            other => Err(format!("unknown session role: {}", other)),
        }
    }
}

impl SendMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SendMode::Normal => "normal",
            SendMode::Wiggum => "wiggum",
        }
    }
}

/// Send mode for user input
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SendMode {
    /// Normal single message send
    #[default]
    Normal,
    /// Wiggum mode - iterative autonomous loop until completion
    /// Proxy will re-send the prompt after each result until Claude responds with "DONE"
    Wiggum,
}

/// Portal projection of Muse model-call counters. Failed calls are not
/// necessarily retried streams and must not inflate `stream_restarts`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MuseCallCounts {
    pub calls: u64,
    pub completed_calls: u64,
    pub failed_calls: u64,
    pub cancelled_calls: u64,
}

/// Additive portal-owned sidecar on a durable Muse terminal event. The native
/// ephemeral run.usage identity remains outside the durable transcript.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MuseTerminalTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muse_call_counts: Option<MuseCallCounts>,
}

/// Optional per-turn reasoning effort override for agents/models that support
/// it. `None` on the wire means "use the agent/model default"; concrete values
/// are deliberately kept small and provider-agnostic.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReasoningEffort::Minimal => "minimal",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::Xhigh => "xhigh",
        }
    }
}

/// A directory entry returned by the launcher's filesystem listing
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DirectoryEntry {
    pub name: String,
    pub is_dir: bool,
}

/// Whether an agent CLI is signed in on a launcher host, gathered alongside
/// the install probe so the settings triage matrix can show a new user exactly
/// what still needs doing on each computer.
///
/// The account label is best-effort and agent-specific (an email, a mode name
/// like `API key`/`Bedrock`, or a provider like `meta`): claude exposes an
/// email + plan, codex an email + plan only in ChatGPT mode, and muse no
/// identity at all by CLI design — so a `None` label under `LoggedIn` is normal,
/// not an error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentLoginStatus {
    /// Not determined — the agent isn't installed, or the probe couldn't read
    /// its auth state. Rendered as a neutral "unknown" cell, never as "logged
    /// out" (which would wrongly imply an actionable login).
    #[default]
    Unknown,
    LoggedOut,
    LoggedIn {
        /// Human label for the cell — an email, or a mode/provider name.
        /// Absent when the agent persists no identity (e.g. muse).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Secondary badge, when the agent reports one (plan / subscription,
        /// e.g. `max`, `plus`, `pro`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
        /// How the credential is supplied, when notable — e.g. `env` for a
        /// key coming from an environment variable rather than a saved file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
}

/// What the user must act on to complete an interactive agent login, relayed
/// from the launcher to the browser (#agent-login).
///
/// Agent-neutral: claude and codex-ChatGPT hand back a URL to open; codex's
/// device-code mode hands back a short code to enter at a verification URL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoginPresentable {
    /// Open this URL in a browser and complete sign-in there.
    AuthUrl { url: String },
    /// Enter `user_code` at `verification_url`.
    DeviceCode {
        user_code: String,
        verification_url: String,
    },
}

/// How the browser finishes the flow after showing the [`LoginPresentable`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoginInteraction {
    /// Present a code field as a fallback alongside polling for browser
    /// approval (Claude). Submit only when the provider asks for a code.
    SubmitCode,
    /// Sign-in completes entirely in the provider's browser/device page
    /// (codex): the portal polls for the async completion.
    AwaitCompletion,
}

/// Terminal (or still-pending) result of an interactive login, relayed to the
/// browser. `done == false` means "keep polling"; on `done` the matrix
/// re-probes to pick up the new signed-in state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentLoginOutcome {
    /// Whether the flow has settled (`false` = still awaiting the user).
    pub done: bool,
    /// On a settled flow, whether sign-in succeeded.
    #[serde(default)]
    pub success: bool,
    /// Human-readable detail — the CLI's own error text on failure, when we
    /// have it. Shown verbatim so a failure is diagnosable, not mysterious.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Result of probing one agent CLI on a launcher host. Built at launcher
/// startup (sent in `LauncherRegister`) and refreshed on demand via
/// `ProbeAgents` when the user opens the launch dialog or the agents settings
/// matrix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentInstall {
    pub agent_type: AgentType,
    /// True iff `<bin> --version` exited successfully.
    pub installed: bool,
    /// Absolute path the launcher's `which` lookup resolved to, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    /// `<bin> --version` stdout, trimmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Sandbox readiness for agents whose TOOL execution depends on host
    /// packages (muse: bubblewrap on Linux). `None` = no sandbox concept
    /// for this agent (claude/codex — serialization unchanged);
    /// `Some(false)` = installed-but-degraded: runs complete but every
    /// tool call fails; `Some(true)` = ready. Degraded is NEVER modeled
    /// as `installed: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_ok: Option<bool>,
    /// Sign-in state for this agent on the host. `#[serde(default)]` =
    /// `Unknown`, so an older launcher that only reports install state
    /// deserializes cleanly (the matrix shows its login cells as unknown).
    #[serde(default)]
    pub login: AgentLoginStatus,
}

/// Info about a connected launcher daemon
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LauncherInfo {
    pub launcher_id: Uuid,
    pub launcher_name: String,
    pub hostname: String,
    pub connected: bool,
    pub running_sessions: u32,
    /// How many of `running_sessions` are mid-turn (busy or rate-limited), by
    /// the same rule `agent-portal message list` uses.
    #[serde(default)]
    pub active_sessions: u32,
    /// Working directory where the launcher process is running
    #[serde(default)]
    pub working_directory: Option<String>,
    /// Launcher binary version
    #[serde(default)]
    pub version: String,
    /// Additive feature flags advertised by the launcher at registration.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// A single open GitHub pull request associated with a session's repository.
///
/// Carried as a list so the session pill can show every open PR (one row per
/// PR, repo-root link above them) and use the branch as a hover tooltip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrRef {
    /// PR number (e.g. 34). Used for the `#34` pill label and sort order.
    pub number: i64,
    /// Full GitHub PR URL.
    pub url: String,
    /// Head branch name (`headRefName`), shown as the pill tooltip.
    pub branch: String,
}

/// API types for HTTP endpoints
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: Uuid,
    pub user_id: Uuid,
    pub session_name: String,
    pub session_key: String,
    pub working_directory: String,
    pub status: SessionStatus,
    pub last_activity: String,
    /// Most recent accepted input sent into this session, initialized to the
    /// session creation time.
    #[serde(default)]
    pub last_messaged_at: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub git_branch: Option<String>,
    /// The current user's role in this session (owner, editor, viewer)
    pub my_role: SessionRole,
    /// Hostname of the machine running the session
    #[serde(default)]
    pub hostname: String,
    /// Launcher ID if this session was started by a launcher
    #[serde(default)]
    pub launcher_id: Option<Uuid>,
    /// Version of the connected launcher that owns this session, when known.
    ///
    /// This is a live connection property, not persisted session state, so it
    /// is absent when the launcher is disconnected or the session did not
    /// originate from a launcher.
    #[serde(default)]
    pub launcher_version: Option<String>,
    /// GitHub PR URL for the current branch
    #[serde(default)]
    pub pr_url: Option<String>,
    /// GitHub repository URL
    #[serde(default)]
    pub repo_url: Option<String>,
    /// All open PRs in the session's repo, sorted by number. Drives the pill's
    /// PR list (one row each) and the `#34 #35` collapsed label.
    #[serde(default)]
    pub open_prs: Vec<PrRef>,
    /// Which agent CLI backs this session (claude or codex)
    #[serde(default)]
    pub agent_type: AgentType,
    /// Proxy client version string (e.g. "1.3.39")
    #[serde(default)]
    pub client_version: Option<String>,
    /// Scheduled task ID if this session was spawned by a scheduled task
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_id: Option<Uuid>,
    /// Server-side pause flag. Paused sessions are resumable on demand but
    /// launchers must not auto-restart them during reconnect/startup.
    #[serde(default)]
    pub paused: bool,
    /// Arguments used when launching the agent CLI.
    #[serde(default)]
    pub claude_args: Vec<String>,
    /// Most recently observed model id for this session (last turn wins), e.g.
    /// `"claude-opus-4-8"`. Populated from `sessions.last_model` on the wire;
    /// the rail renders a compact version of it (see
    /// [`compact_model_version`]) as a watermark on the pill. `None` until the
    /// session has completed a turn with a known model. `#[serde(default)]`
    /// keeps older proxies/clients wire-compatible.
    #[serde(default)]
    pub last_model: Option<String>,
    /// Parent of an agent-created child. Null for human-created sessions.
    #[serde(default)]
    pub spawned_by: Option<Uuid>,
    /// Root=1; retained even when a parent is deleted, so depth cannot reset.
    #[serde(default = "default_spawn_depth")]
    pub spawn_depth: u32,
    /// Source portal session for a fork. The agent history remains local to the
    /// source launcher; this link provides durable portal-side provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_session_id: Option<Uuid>,
    /// Agent-native turn id used as the fork point (Codex only). `None` means
    /// the latest persisted turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_point_turn_id: Option<String>,
}

fn default_spawn_depth() -> u32 {
    1
}
