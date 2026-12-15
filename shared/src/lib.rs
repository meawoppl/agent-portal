// Ratchet for the workspace unwrap/expect deny (#1165 item 8): this crate
// still has production unwrap/expect; remove this allow as it is cleaned.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod claude_cost;
pub mod claude_effort;

pub mod build_info;

/// Launcher capability advertised by versions that honor
/// `ServerToLauncher::LaunchSession.create_worktree`.
pub const LAUNCHER_CAPABILITY_CREATE_WORKTREE: &str = "launch.create_worktree";
/// Launcher capability advertised by versions that create and conservatively
/// clean launcher-owned scratch worktrees.
pub const LAUNCHER_CAPABILITY_SCRATCH_WORKTREE: &str = "launch.scratch_worktree";
/// Launcher supports policy-gated child launches and passes session-bound
/// credentials to the child agent process.
pub const LAUNCHER_CAPABILITY_CLI_SPAWN: &str = "launcher.cli_spawn";
/// Launcher capability advertised by versions that can resolve local agent
/// state and fork a session on the source host.
pub const LAUNCHER_CAPABILITY_FORK_SESSION: &str = "launch.fork_session";
/// History recovery preflight and durable native/context launch recipes.
pub const LAUNCHER_CAPABILITY_HISTORY_RESTORE: &str = "session.history_restore_v1";

/// Codex discovery/import using the native app-server API.
pub const LAUNCHER_CAPABILITY_IMPORT_CODEX: &str = "session.import_codex_v1";
/// Restoring an archived Claude/Codex session by re-binding its native
/// conversation (`ServerToLauncher::PrepareSessionRestore`).
pub const LAUNCHER_CAPABILITY_RESTORE_SESSION: &str = "session.restore_v1";

/// Launcher supports inventory and per-session plugin skill selection.
pub const LAUNCHER_CAPABILITY_SESSION_PLUGINS: &str = "session.plugins";

/// Launcher capability advertised by versions that honor
/// `ServerToLauncher::Restart` (restart the process without updating the binary).
pub const LAUNCHER_CAPABILITY_RESTART: &str = "launcher.restart";

/// Launcher capability advertised by versions that understand
/// `ServerToLauncher::LauncherHeartbeatAck`. The backend only echoes heartbeat
/// acks to launchers that advertise this, so older launchers never see an
/// undecodable frame (#1366).
pub const LAUNCHER_CAPABILITY_RUN_SCHEDULED_TASK: &str = "launcher.run_scheduled_task";
pub const LAUNCHER_CAPABILITY_HEARTBEAT_ACK: &str = "launcher.heartbeat_ack";
/// Launcher capability advertised by versions that answer
/// `ServerToLauncher::Summarize` with a one-shot cheap-model call.
pub const LAUNCHER_CAPABILITY_SUMMARIZE: &str = "launcher.summarize_v1";
/// Backend supports fresh human checkpoint decisions and has enabled them.
pub const SERVER_CAPABILITY_HUMAN_CHECKPOINTS: &str = "server.managed_human_checkpoints_v1";
/// Backend capability advertised in `LauncherRegisterAck`: the backend
/// accepts `LauncherToServer::SystemStats` frames between heartbeats, so a
/// launcher may report resource usage every few seconds instead of only on
/// the 30 s heartbeat. Launchers never send the frame without seeing it.
pub const SERVER_CAPABILITY_SYSTEM_STATS: &str = "server.system_stats";
pub const SERVER_CAPABILITY_DURABLE_LAUNCH: &str = "server.durable_launch";
pub const SERVER_CAPABILITY_CONTINUATION_RECEIPTS: &str = "server.continuation_receipts";
pub const SERVER_CAPABILITY_SCHEDULED_INPUT_RECEIPTS: &str = "server.scheduled_input_receipts";

/// Default git-worktree branch shape for unnamed worktree launches:
/// `session-<YYYYMMDD-HHMMSS>`. Single source of truth shared by the backend
/// (which mints the display name before the launcher runs) and the launcher
/// (which falls back to it when no branch is supplied), so the two can never
/// drift apart and leave the rail showing a name that matches no branch.
pub const WORKTREE_BRANCH_PREFIX: &str = "session-";
/// `chrono` format string for [`WORKTREE_BRANCH_PREFIX`] timestamps.
pub const WORKTREE_BRANCH_TIME_FORMAT: &str = "%Y%m%d-%H%M%S";

/// Tokyo-Night data-visualization palette shared by charts, sparklines, and
/// terminal colors. CSS theme tokens remain in the stylesheets where the
/// browser can resolve them directly.
pub mod palette {
    pub const ACCENT_BLUE: &str = "#7aa2f7";
    pub const ACCENT_GREEN: &str = "#9ece6a";
    pub const ACCENT_RED: &str = "#f7768e";
    pub const ACCENT_ORANGE: &str = "#e0af68";
    pub const ACCENT_PURPLE: &str = "#bb9af7";
    pub const ACCENT_TEAL: &str = "#7dcfff";
    pub const MUTED_GRAY: &str = "#565f89";
    pub const TEXT_LIGHT: &str = "#c0caf5";
}

/// Proxy capability advertised by versions that can open the dedicated binary
/// data-plane socket for port forwarding (#1506).
///
/// The backend mints a `RegisterAck.tunnel_data_ticket` only for proxies that
/// advertise this, and routes tunnel bytes over the data plane only while such
/// a socket is registered — so a proxy that never advertises it (or whose data
/// socket has dropped) transparently keeps the JSON-over-control-socket path.
///
/// Implies [`TunnelSizing::V1`] (16 KiB frames / 64 KiB window). A proxy that
/// also supports larger frames advertises [`PROXY_CAPABILITY_TUNNEL_BINARY_V2`]
/// *in addition*, never instead — so a v1 backend still recognizes it (#1511).
pub const PROXY_CAPABILITY_TUNNEL_BINARY_V1: &str = "session.tunnel_binary_v1";

/// Proxy capability advertised by versions that can use the larger
/// [`TunnelSizing::V2`] profile on the binary data plane (#1511).
///
/// The 16 KiB/64 KiB v1 sizing was chosen when tunnel bytes shared the control
/// socket; on the dedicated data plane it is the throughput limiter, but the
/// frame size and credit window are a cross-version contract — the receiver
/// closes any stream whose frame exceeds the agreed `max_chunk`, and both ends
/// seed credit from the agreed `initial_window`. So the larger sizing can't be a
/// constant bump: it is negotiated. The backend picks
/// [`TunnelSizing::V2`] only when the proxy advertises this, and echoes the
/// agreed profile in `RegisterAck.tunnel_sizing`. A v2 proxy still advertises
/// [`PROXY_CAPABILITY_TUNNEL_BINARY_V1`] too, so a v1 backend keeps working.
pub const PROXY_CAPABILITY_TUNNEL_BINARY_V2: &str = "session.tunnel_binary_v2";

// Proxy token types in separate module
pub mod codex_errors;
pub mod codex_media;
pub mod proxy_tokens;
pub use proxy_tokens::*;

// Typed WebSocket endpoint definitions
pub mod endpoints;
pub use endpoints::*;

// Portal metadata sidecar helpers
pub mod message_metadata;
pub use message_metadata::{content_value_or_fallback, created_at_iso, display_at_iso};

// Media-type policy shared by the `agent-portal show` CLI and backend
pub mod media;

/// serde default for continuation `reason` fields: pre-`reason` wire payloads
/// (older launchers/backends) deserialize as a usage-limit continuation, the
/// only kind that existed before overload auto-retry.
pub(crate) fn default_continuation_reason() -> String {
    CONTINUATION_REASON_LIMIT.to_string()
}

// Protocol constants shared between backend and proxy
pub mod protocol;

// String/number formatting helpers shared between frontend and native crates
pub mod fmt;

// Blank-string guard shared between frontend and native crates
pub mod strings;

/// What secret redaction puts in place of a masked value. Streaming deltas
/// can't be matched piecewise, so while rules apply every delta's text
/// arrives as exactly this string; live views show a placeholder instead.
pub const SECRET_MASK: &str = "[secret redacted]";

// Poison-tolerant std Mutex locking shared between native crates
pub mod sync;

// HTTP<->WebSocket scheme helpers shared between frontend and native crates
pub mod urls;

// Timezone canonicalization (abbreviation -> IANA) shared across crates
pub mod timezone;

// ISO timestamp normalization (timezone-less → UTC)
pub mod time;

// `<system-reminder>` splitting, shared by the frontend renderer (collapse to
// a bar) and backend text classification (strip before summarizing)
pub mod render_budget;

pub mod system_reminder;

// Live previews of selected Claude tool argument fields
pub mod tool_input_preview;

// Substantive-user-message detection (the history viewer's "User msgs" count)
pub mod user_messages;

// Compact model-version extraction for the session-pill watermark
pub mod model_version;
pub use model_version::{compact_model_version, context_window_for};

// API client types and trait
pub mod api;
pub mod audit;
pub mod live_preview;
pub mod local_frame;

/// Consumer-specific views of the plugin manifest format.
pub mod plugin_manifest;
pub use api::{
    format_bytes_short, AgentSessionInfo, AgentSessionsResponse, CodexPermissionInput,
    ErrorMessage, LaunchSpec, ModelUsage, ModelUsageEntry, SendAgentMessageRequest,
    SendAgentMessageResponse, ServiceKind, ServiceStats, SystemSample, TurnMetrics,
    TurnMetricsResponse, WorktreeMode,
};
pub use local_frame::{LocalFrame, UserFrame, ERROR_MESSAGE_TYPE};

/// Default backend URL based on build profile.
/// Release builds point to `wss://txcl.io`, debug builds to `ws://localhost:3000`.
pub fn default_backend_url() -> &'static str {
    if cfg!(debug_assertions) {
        "ws://localhost:3000"
    } else {
        "wss://txcl.io"
    }
}

// Re-export claude-codes types for frontend message parsing
pub use claude_codes::io::{
    Citation, ContentBlock, ImageBlock, ImageSource, ImageSourceType, MediaType,
    PermissionSuggestion, TextBlock, ThinkingBlock, ToolResultBlock, ToolResultContent,
    ToolUseBlock,
};

// Re-export claude-codes output types for typed parsing.
pub use claude_codes::io::{
    AnthropicError, AssistantMessage, AssistantUsage, CommandLifecycleMessage,
    CommandLifecycleState, ConversationResetMessage, MessageContent, RateLimitEvent, ResultMessage,
    ServerToolUse, SystemMessage, SystemSubtype, TaskNotificationMessage, TaskProgressMessage,
    TaskStartedMessage, TaskStatus, TaskType, TaskUsage, UserMessage,
};
pub use claude_codes::CacheCreationDetails;
pub use claude_codes::ClaudeOutput;
pub use claude_codes::FastModeDisabledReason;

// Re-export typed tool-input types so frontend renderers can match on enum
// variants instead of poking at JSON field names.
pub use claude_codes::tool_inputs::{
    AskUserQuestionInput, BashInput, EditInput, GlobInput, GrepInput, MultiEditInput,
    MultiEditOperation, Question, QuestionOption, ReadInput, TaskInput, TodoItem, TodoStatus,
    TodoWriteInput, ToolInput, WebFetchInput, WebSearchInput, WriteInput,
};
pub use claude_codes::{AllowedPrompt, ExitPlanModeInput};

/// Returns true when a system message marks the END of a context compaction.
///
/// The CLI uses several spellings depending on version and code path, so this
/// helper centralizes the predicate. Callers should use this instead of
/// inlining the disjunction.
pub fn is_compaction_boundary(sys: &SystemMessage) -> bool {
    sys.is_compact_boundary()
        || matches!(
            sys.subtype.as_str(),
            "compaction" | "context_compaction" | "summary"
        )
}

/// Which agent CLI backs a session
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum AgentType {
    #[default]
    Claude,
    Codex,
    /// Meta Muse Code (`muse` CLI) — journal-stream agent, spawn-per-turn.
    Muse,
    /// Google Antigravity (`localharness`) preview agent.
    Antigravity,
}

impl AgentType {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentType::Claude => "claude",
            AgentType::Codex => "codex",
            AgentType::Muse => "muse",
            AgentType::Antigravity => "antigravity",
        }
    }

    /// Parse a stored/transmitted agent-type string, falling back to the
    /// default (`Claude`) on unknown or garbage input. The DB keeps
    /// `agent_type` as text, so every read path needs the same tolerant
    /// decode — one helper instead of a dozen `parse().unwrap_or(_)` spells.
    pub fn parse_or_default(s: &str) -> Self {
        s.parse().unwrap_or_default()
    }

    /// Human-facing label ("Claude", "Codex", "Muse") for dropdowns, chips,
    /// and settings titles. Single source of truth so the frontend never
    /// re-matches the enum just to capitalize the wire name.
    pub fn display_name(self) -> &'static str {
        match self {
            AgentType::Claude => "Claude",
            AgentType::Codex => "Codex",
            AgentType::Muse => "Muse",
            AgentType::Antigravity => "Antigravity",
        }
    }

    /// The command that installs this agent's CLI, as structured data so the
    /// launcher (which runs it) and the frontend (which displays it for the
    /// user to confirm) agree on exactly one thing.
    ///
    /// Claude uses Anthropic's **native installer** (a standalone binary
    /// into `~/.local/bin`, which the launcher's service PATH already
    /// includes — see `launcher::service::path_with_local_bin`). It replaced
    /// `npm install -g @anthropic-ai/claude-code`, which failed on stock
    /// hosts two independent ways: the CLI requires node >= 22 (EBADENGINE
    /// on distro node), and the default global prefix `/usr/local/lib` is
    /// root-owned (EACCES for the launcher's user). The native binary
    /// bundles its runtime and installs per-user, so neither applies.
    ///
    /// Muse likewise ships only an installer script at 0.1.0 (no
    /// npm/Homebrew package, no self-update subcommand). For both, the
    /// pipeline is wrapped in `bash -c` with **static** arguments — no
    /// interpolation, no injection surface — and the confirmation modal
    /// renders the whole line via [`AgentInstallCommand::display`], so the
    /// user sees they are piping a remote script to a shell before they
    /// approve it.
    ///
    /// Codex stays on npm: OpenAI publishes no curl installer, and its npm
    /// package bundles a native binary (no node-version cliff). It installs
    /// with `--prefix ~/.local`, so the binary lands in `~/.local/bin` like
    /// Claude's: the default global prefix is root-owned on distro node, where
    /// a plain `npm install -g` fails with EACCES for the launcher's user. npm
    /// expands the leading `~/` itself, so no shell is involved and the
    /// displayed line runs as shown. Windows uses
    /// [`AgentType::windows_install_command`].
    pub fn install_command(self) -> AgentInstallCommand {
        match self {
            AgentType::Claude => AgentInstallCommand {
                program: "bash",
                args: vec!["-c", "curl -fsSL https://claude.ai/install.sh | bash"],
            },
            AgentType::Codex => AgentInstallCommand {
                program: "npm",
                args: vec!["install", "-g", "--prefix", "~/.local", "@openai/codex"],
            },
            AgentType::Muse => AgentInstallCommand {
                program: "bash",
                args: vec!["-c", "curl -fsSL https://dev.meta.ai/install.sh | bash"],
            },
            AgentType::Antigravity => AgentInstallCommand {
                program: "bash",
                args: vec![
                    "-c",
                    "set -euo pipefail; tmp=$(mktemp -d); python3 -m pip download google-antigravity --no-deps -d \"$tmp\"; mkdir -p ~/.local/bin; unzip -o -j \"$tmp\"/*.whl 'google/antigravity/bin/localharness' -d ~/.local/bin; chmod +x ~/.local/bin/localharness",
                ],
            },
        }
    }

    /// The install command on a Windows launcher. Codex keeps npm's default
    /// global prefix there: `%APPDATA%\npm` is already per-user and on PATH,
    /// whereas `~/.local` would leave `codex` off PATH (npm puts Windows
    /// shims in the prefix itself, not in `bin`).
    pub fn windows_install_command(self) -> AgentInstallCommand {
        match self {
            AgentType::Codex => AgentInstallCommand {
                program: "npm",
                args: vec!["install", "-g", "@openai/codex"],
            },
            other => other.install_command(),
        }
    }
}

/// A resolved install command: a program and its arguments, ready to spawn or
/// to render as `program args…` for a confirmation prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInstallCommand {
    pub program: &'static str,
    pub args: Vec<&'static str>,
}

impl AgentInstallCommand {
    /// The command as a single shell-style line, e.g.
    /// `npm install -g @openai/codex`. Display only — the launcher spawns
    /// `program`/`args` directly, never a shell.
    pub fn display(&self) -> String {
        let mut line = String::from(self.program);
        for arg in &self.args {
            line.push(' ');
            line.push_str(arg);
        }
        line
    }
}

impl std::fmt::Display for AgentType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AgentType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(AgentType::Claude),
            "codex" => Ok(AgentType::Codex),
            "muse" => Ok(AgentType::Muse),
            "antigravity" | "localharness" => Ok(AgentType::Antigravity),
            other => Err(format!("unknown agent type: {}", other)),
        }
    }
}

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Active,
    Inactive,
    Disconnected,
    Replaced,
}

impl SessionStatus {
    pub fn as_str(&self) -> &str {
        match self {
            SessionStatus::Active => "active",
            SessionStatus::Inactive => "inactive",
            SessionStatus::Disconnected => "disconnected",
            SessionStatus::Replaced => "replaced",
        }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    System,
    Assistant,
    User,
    Result,
    Error,
    Portal,
    #[serde(other)]
    Unknown,
}

impl MessageRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Assistant => "assistant",
            Self::User => "user",
            Self::Result => "result",
            Self::Error => "error",
            Self::Portal => "portal",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a message-type string; any unrecognized value maps to `Unknown`.
    pub fn from_type_str(s: &str) -> Self {
        match s {
            "system" => Self::System,
            "assistant" => Self::Assistant,
            "user" => Self::User,
            "result" => Self::Result,
            "error" => Self::Error,
            "portal" => Self::Portal,
            _ => Self::Unknown,
        }
    }
}

impl std::fmt::Display for MessageRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A portal-originated message that can carry text or images.
/// Serializes with `"type": "portal"` for the frontend's `ClaudeMessage` enum.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalMessage {
    /// Always "portal" — used as the serde tag for ClaudeMessage dispatch
    #[serde(rename = "type")]
    pub message_type: String,
    pub content: Vec<PortalContent>,
    /// This envelope is an input composed by the portal, delivered literally
    /// rather than interpreted as human CLI commands or at-mentions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automated: bool,
}

impl PortalMessage {
    /// The invariant `"type"` tag value for portal messages.
    pub const MESSAGE_TYPE: &'static str = "portal";

    /// Build a portal message with the invariant `"type":"portal"` tag.
    pub fn with_content(content: Vec<PortalContent>) -> Self {
        Self {
            message_type: Self::MESSAGE_TYPE.to_string(),
            content,
            automated: false,
        }
    }

    pub fn text(text: String) -> Self {
        Self::with_content(vec![PortalContent::Text { text }])
    }

    /// Durable input provenance: preserved in pending rows and replayed with
    /// the prompt, so reconnects cannot turn automation into human commands.
    pub fn automated_prompt(text: String) -> Self {
        Self {
            automated: true,
            ..Self::text(text)
        }
    }

    /// Convert durable automation envelopes into backwards-compatible wire
    /// text plus additive provenance. Older proxies ignore the new flag and
    /// still receive the prompt rather than a JSON envelope as its text.
    pub fn input_wire_parts(content: serde_json::Value) -> (serde_json::Value, bool) {
        if let Ok(portal) = serde_json::from_value::<Self>(content.clone()) {
            if portal.message_type == Self::MESSAGE_TYPE && portal.automated {
                if let Some(text) = portal.agent_facing_text() {
                    return (serde_json::Value::String(text), true);
                }
            }
        }
        (content, false)
    }

    /// Restore additive wire provenance for the common input classifier.
    pub fn input_with_provenance(content: serde_json::Value, automated: bool) -> serde_json::Value {
        match content {
            serde_json::Value::String(text) if automated => Self::automated_prompt(text).to_json(),
            other => other,
        }
    }

    pub fn image(media_type: String, data: String) -> Self {
        Self::with_content(vec![PortalContent::Image {
            media_type,
            data,
            file_path: None,
            file_size: None,
            source_type: None,
        }])
    }

    pub fn image_with_info(
        media_type: String,
        data: String,
        file_path: Option<String>,
        file_size: Option<u64>,
    ) -> Self {
        Self::with_content(vec![PortalContent::Image {
            media_type,
            data,
            file_path,
            file_size,
            source_type: None,
        }])
    }

    /// Build a portal message carrying a video served from a backend media URL
    /// (`agent-portal show <file.mp4>`). `data` is the served-media URL path
    /// (e.g. `/api/media/{id}`); `source_type` is always `"url"`.
    pub fn video_with_info(
        media_type: String,
        url: String,
        file_path: Option<String>,
        file_size: Option<u64>,
    ) -> Self {
        Self::with_content(vec![PortalContent::Video {
            media_type,
            data: url,
            file_path,
            file_size,
            source_type: Some("url".to_string()),
        }])
    }

    /// Build an audio message whose bytes are served at `url`.
    pub fn audio_with_info(
        media_type: String,
        url: String,
        file_path: Option<String>,
        file_size: Option<u64>,
    ) -> Self {
        Self::with_content(vec![PortalContent::Audio {
            media_type,
            data: url,
            file_path,
            file_size,
        }])
    }

    /// Build a collapsible "portal features reminder" message — same envelope
    /// as text/image portal messages, rendered with a header bar and a
    /// click-to-expand body on the frontend.
    pub fn reminder(title: String, body: String) -> Self {
        Self::with_content(vec![PortalContent::Reminder { title, body }])
    }

    /// Store the original notice so secret redaction runs before its body is
    /// wrapped for agent delivery, including when replaying an offline input.
    pub fn automated_reminder(title: String, body: String) -> Self {
        Self {
            automated: true,
            ..Self::reminder(title, body)
        }
    }

    pub fn continuation_prompt(
        continuation_id: Uuid,
        reset_at: String,
        status: String,
        source_message: String,
        reason: String,
    ) -> Self {
        Self::with_content(vec![PortalContent::ContinuationPrompt {
            continuation_id,
            reset_at,
            status,
            source_message,
            reason,
        }])
    }

    /// Build an explicit inter-agent message event. The proxy converts this
    /// envelope to agent-facing text before delivery, while the frontend
    /// renders the typed event directly.
    pub fn agent_message(from_agent_type: String, from_session_id: String, text: String) -> Self {
        Self::with_content(vec![PortalContent::AgentMessage {
            from_agent_type,
            from_session_id,
            text,
        }])
    }

    /// Text form to send to the agent for portal event envelopes that have an
    /// agent-facing representation.
    pub fn agent_facing_text(&self) -> Option<String> {
        match self.content.as_slice() {
            [PortalContent::Text { text }] if self.automated => Some(text.clone()),
            [PortalContent::Reminder { body, .. }] if self.automated => {
                // A user-supplied group goal may quote the closing tag. Keep
                // the entire notice collapsed without changing CLI examples.
                let body = body.replace("</system-reminder>", "&lt;/system-reminder&gt;");
                Some(format!("<system-reminder>\n{body}\n</system-reminder>"))
            }
            [PortalContent::AgentMessage {
                from_agent_type,
                from_session_id,
                text,
            }] => {
                let reminder = agent_message_reply_reminder(from_session_id);
                Some(format!(
                    "[message from {from_agent_type} {from_session_id}]\n{text}\n\n\
<system-reminder>\n\
{reminder}\n\
</system-reminder>"
                ))
            }
            [PortalContent::SecretDrop { path, file_size }] => Some(format!(
                "[secret file from user: {path}, {file_size} bytes]\n\
The file contains sensitive material. Use it directly without printing, echoing, or quoting its contents."
            )),
            _ => None,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// Body of the reminder shown and sent with an inter-agent message.
///
/// The agent-facing prompt and the typed transcript card share this text so
/// Claude's echoed-input path and Codex's synthetic-input path explain the
/// same reply workflow without maintaining two copies.
pub fn agent_message_reply_reminder(from_session_id: &str) -> String {
    let reply_session_id = short_session_id(from_session_id);
    format!(
        "This message came from another agent. Reply to that agent, not the user.\n\
Sender session id: {from_session_id}\n\
Reply with:\n\
agent-portal message send {reply_session_id} \"your reply\""
    )
}

/// Short session-id display length: first 8 hex chars, dash-stripped.
pub const SHORT_SESSION_ID_LEN: usize = 8;

/// First [`SHORT_SESSION_ID_LEN`] hex chars of a session [`Uuid`], for display.
///
/// Same rendering as [`short_session_id`], but takes the typed id directly so
/// callers holding a `Uuid` don't format an intermediate `String` first.
#[must_use]
pub fn short_uuid(id: &Uuid) -> String {
    let b = id.as_bytes();
    format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
}

/// First [`SHORT_SESSION_ID_LEN`] hex chars of a session id, dash-stripped,
/// for display.
///
/// Single home for the short-id shape so the reply reminder an agent acts on
/// and the peek summary it reads name the same session the same way.
/// Non-UUID input passes through untouched rather than being sliced
/// mid-string.
#[must_use]
pub fn short_session_id(session_id: &str) -> String {
    let compact = session_id.replace('-', "");
    if compact.len() >= SHORT_SESSION_ID_LEN && compact.chars().all(|c| c.is_ascii_hexdigit()) {
        compact.chars().take(SHORT_SESSION_ID_LEN).collect()
    } else {
        session_id.to_string()
    }
}

/// Normalize a session/user UUID prefix for lookup: trim, strip dashes,
/// lowercase. Returns `None` when nothing remains or non-hex chars are
/// present, so every caller agrees on what counts as a searchable prefix.
///
/// Single home for the shape the launcher CLI (`message send --agent`) and
/// the archive history filter both match against hyphen-free UUID hex.
#[must_use]
pub fn normalize_uuid_prefix(raw: &str) -> Option<String> {
    let compact = raw.trim().replace('-', "").to_ascii_lowercase();
    if compact.is_empty() || !compact.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(compact)
}

/// True when `id`'s hyphen-free lowercase hex rendering starts with `prefix`
/// (dashes, case, and surrounding whitespace tolerated via
/// [`normalize_uuid_prefix`]).
#[must_use]
pub fn uuid_matches_prefix(id: &Uuid, prefix: &str) -> bool {
    normalize_uuid_prefix(prefix)
        .is_some_and(|normalized| id.simple().to_string().starts_with(&normalized))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PortalContent {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
        /// "base64" (default) or "url" (served from /api/images/{id})
        #[serde(default)]
        source_type: Option<String>,
    },
    /// A video displayed inline in the transcript via `agent-portal show
    /// <file>`. Unlike images, video bytes are never inlined as base64 — `data`
    /// is always a served-media URL (`/api/media/{id}`), so `source_type` is
    /// `"url"`. The frontend renders a `<video controls>` element and degrades
    /// to a "media expired" placeholder when the URL 404s (the store is bounded
    /// by TTL/size, so the transcript row can outlive the bytes).
    Video {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
        #[serde(default)]
        source_type: Option<String>,
    },
    /// Audio displayed inline via `agent-portal show <file>`. Served from the
    /// same on-disk store as video (`data` is `/api/media/{id}`), rendered as
    /// an `<audio controls>` player with the same "media expired" fallback.
    Audio {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
    },
    /// A legacy portable figure. Local active figure playback has been removed;
    /// the frontend renders the embedded poster as an inert transcript fallback.
    Figure {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
        schema: u32,
        renderer_version: String,
        width_px: u32,
        height_px: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poster_base64: Option<String>,
        #[serde(default)]
        animated: bool,
        #[serde(default)]
        duration: f64,
        /// Host-rendered parameter controls in artifact declaration order.
        /// Track/grid data remains inside the canonical artifact.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        controls: Vec<PortableFigureControl>,
        /// True when host policy cannot expose the complete manifest. The
        /// durable artifact remains available through its honest poster.
        #[serde(default)]
        controls_unsupported: bool,
    },
    /// Collapsible "portal features reminder" emitted at session start and
    /// after compaction boundaries. The body is markdown — rendered through
    /// the same pipeline as text portal messages — and lives behind a
    /// click-to-expand header on the frontend so it doesn't clutter the
    /// scrollback.
    Reminder {
        title: String,
        body: String,
    },
    /// A Markdown document an agent displayed with `agent-portal show
    /// <file>.md`. The text is stored inline (not in a TTL media store), so the
    /// card survives reloads, retention and archiving like any message.
    Document {
        markdown: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        file_size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default)]
        collapsed: bool,
    },
    /// Action card shown when Claude reports a hard session limit. The
    /// frontend may schedule a one-shot continuation for `reset_at`; the
    /// launcher only injects it if the original local process is still alive.
    ContinuationPrompt {
        continuation_id: Uuid,
        reset_at: String,
        status: String,
        source_message: String,
        /// `CONTINUATION_REASON_LIMIT` (default; omitted by older backends) or
        /// `CONTINUATION_REASON_OVERLOADED` — lets the card render overload
        /// auto-retry wording instead of the usage-limit wording.
        #[serde(default = "default_continuation_reason")]
        reason: String,
    },
    /// A proxy reconnect. No longer emitted — reconnects are only logged — but
    /// kept so stored transcripts still deserialize; the frontend hides it.
    #[serde(rename = "connection_cycle")]
    ConnectionCycle {
        /// Human-readable outage length, e.g. `"35s"`. `None` when the proxy
        /// had no recorded disconnect instant to measure from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration: Option<String>,
    },
    /// Typed event for an inter-agent message. This replaces UI parsing of
    /// the agent-facing `[message from ...]` text prefix for new messages.
    #[serde(rename = "agent_message")]
    AgentMessage {
        from_agent_type: String,
        from_session_id: String,
        text: String,
    },
    /// Content-free transcript record for a composer buffer delivered through
    /// the secret-drop upload path. Only the committed path and byte count are
    /// persisted; the file bytes never enter an AgentInput frame.
    #[serde(rename = "secret_drop")]
    SecretDrop {
        path: String,
        file_size: u64,
    },
    /// Inert history pointer. Live controls must fetch and authorize server
    /// request state for the current session; a transcript cannot grant access.
    #[serde(rename = "secret_access_request")]
    SecretAccessRequest {
        request_id: Uuid,
    },
    /// Opaque pointer to an owner-reviewed, write-only secret batch.
    #[serde(rename = "secret_deposit_proposal")]
    SecretDepositProposal {
        request_id: Uuid,
    },
    /// One server-authorized approval card for a bounded credential set.
    #[serde(rename = "secret_access_group")]
    SecretAccessGroup {
        request_id: Uuid,
    },
}

/// A bounded, declarative slider exposed by a portable figure. The host owns
/// the DOM control; the sandboxed renderer owns normalization and figure state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortableFigureControl {
    pub label: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
}

impl std::fmt::Debug for PortalContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text { text } => f.debug_struct("Text").field("text", text).finish(),
            Self::ConnectionCycle { duration } => f
                .debug_struct("ConnectionCycle")
                .field("duration", duration)
                .finish(),
            Self::Image {
                media_type,
                data,
                file_path,
                file_size,
                source_type,
            } => f
                .debug_struct("Image")
                .field("media_type", media_type)
                .field("data", &format_args!("<{} bytes>", data.len()))
                .field("file_path", file_path)
                .field("file_size", file_size)
                .field("source_type", source_type)
                .finish(),
            Self::Video {
                media_type,
                data,
                file_path,
                file_size,
                source_type,
            } => f
                .debug_struct("Video")
                .field("media_type", media_type)
                .field("data", data)
                .field("file_path", file_path)
                .field("file_size", file_size)
                .field("source_type", source_type)
                .finish(),
            Self::Audio {
                media_type,
                data,
                file_path,
                file_size,
            } => f
                .debug_struct("Audio")
                .field("media_type", media_type)
                .field("data", data)
                .field("file_path", file_path)
                .field("file_size", file_size)
                .finish(),
            Self::Figure {
                data,
                file_path,
                file_size,
                schema,
                renderer_version,
                animated,
                duration,
                ..
            } => f
                .debug_struct("Figure")
                .field("data", data)
                .field("file_path", file_path)
                .field("file_size", file_size)
                .field("schema", schema)
                .field("renderer_version", renderer_version)
                .field("animated", animated)
                .field("duration", duration)
                .finish(),
            Self::Reminder { title, body } => f
                .debug_struct("Reminder")
                .field("title", title)
                .field("body", &format_args!("<{} bytes>", body.len()))
                .finish(),
            Self::Document {
                markdown,
                file_path,
                file_size,
                title,
                collapsed,
            } => f
                .debug_struct("Document")
                .field("markdown", &format_args!("<{} bytes>", markdown.len()))
                .field("file_path", file_path)
                .field("file_size", file_size)
                .field("title", title)
                .field("collapsed", collapsed)
                .finish(),
            Self::ContinuationPrompt {
                continuation_id,
                reset_at,
                status,
                source_message,
                reason,
            } => f
                .debug_struct("ContinuationPrompt")
                .field("continuation_id", continuation_id)
                .field("reset_at", reset_at)
                .field("status", status)
                .field("source_message", source_message)
                .field("reason", reason)
                .finish(),
            Self::AgentMessage {
                from_agent_type,
                from_session_id,
                text,
            } => f
                .debug_struct("AgentMessage")
                .field("from_agent_type", from_agent_type)
                .field("from_session_id", from_session_id)
                .field("text", text)
                .finish(),
            Self::SecretDepositProposal { request_id } => f
                .debug_struct("SecretDepositProposal")
                .field("request_id", request_id)
                .finish(),
            Self::SecretAccessGroup { request_id } => f
                .debug_struct("SecretAccessGroup")
                .field("request_id", request_id)
                .finish(),
            Self::SecretAccessRequest { request_id } => f
                .debug_struct("SecretAccessRequest")
                .field("request_id", request_id)
                .finish(),
            Self::SecretDrop { path, file_size } => f
                .debug_struct("SecretDrop")
                .field("path", path)
                .field("file_size", file_size)
                .finish(),
        }
    }
}

// ============================================================================
// Device Flow Types (shared between backend and proxy)
// ============================================================================

/// Response from device flow polling
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum DevicePollResponse {
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "complete")]
    Complete {
        access_token: String,
        user_id: String,
        user_email: String,
    },
    #[serde(rename = "expired")]
    Expired,
    #[serde(rename = "denied")]
    Denied,
}

// ============================================================================
// App Configuration (served to frontend)
// ============================================================================

/// Application configuration returned by /api/config endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Transport major and support for the browser Hello/HelloAck handshake.
    /// Missing means a legacy v1 server; a failed config fetch is not legacy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    /// Custom title for the app (displayed in top bar)
    /// Defaults to "Agent Portal" if not configured; override with APP_TITLE env var
    pub app_title: String,
    /// Backend server version string (e.g. "1.3.24")
    pub server_version: String,
    /// Short git commit hash of the running server (#1386). `#[serde(default)]`
    /// so an older backend that omits it degrades to empty (frontend hides it).
    #[serde(default)]
    pub git_hash: String,
    /// Build/deploy timestamp of the running server, Pacific time (#1386).
    #[serde(default)]
    pub build_time: String,
    /// When set, replaces the marketing splash page with a minimal login page
    /// displaying this text as the heading. Set via SPLASH_TEXT env var.
    #[serde(default)]
    pub splash_text: Option<String>,
    /// Whether the long-term session archive is enabled
    /// (`PORTAL_SESSION_ARCHIVE_BACKEND`). Drives history-aware UI copy:
    /// closing a session preserves archived history only when this is true.
    #[serde(default)]
    pub archive_enabled: bool,
    /// Login providers this deploy has credentials for, in the order they
    /// should be offered (`"google"`, `"github"`). The splash page renders one
    /// button per entry, so a provider without credentials is never shown — a
    /// button that always 404s is worse than no button.
    ///
    /// Empty in dev mode, where login is bypassed entirely.
    #[serde(default)]
    pub auth_providers: Vec<String>,
    /// Whether the server can transcribe audio itself. When false the frontend
    /// keeps using the browser's Web Speech API, which is why this is a
    /// capability flag rather than a provider name — the client only needs to
    /// know which capture path to take.
    #[serde(default)]
    pub stt_enabled: bool,
}

#[cfg(test)]
mod agent_install_serde_tests {
    use super::*;

    fn install(agent_type: AgentType, sandbox_ok: Option<bool>) -> AgentInstall {
        AgentInstall {
            agent_type,
            installed: true,
            resolved_path: Some("/usr/bin/x".to_string()),
            version: Some("1.0".to_string()),
            sandbox_ok,
            login: AgentLoginStatus::Unknown,
        }
    }

    /// Agents with no sandbox concept must serialize EXACTLY as before the
    /// field existed — absent, not `null`. Otherwise every existing
    /// AgentInstall consumer sees a new key.
    #[test]
    fn sandbox_ok_absent_from_claude_and_codex_json() {
        for agent in [AgentType::Claude, AgentType::Codex] {
            let json = serde_json::to_value(install(agent, None)).unwrap();
            assert!(
                json.get("sandbox_ok").is_none(),
                "{agent:?} JSON must not carry a sandbox_ok key: {json}"
            );
        }
    }

    /// Muse carries the field when it has something to say.
    #[test]
    fn sandbox_ok_present_for_muse_when_known() {
        let json = serde_json::to_value(install(AgentType::Muse, Some(false))).unwrap();
        assert_eq!(json["sandbox_ok"], serde_json::json!(false));
    }

    /// Payloads written by an older launcher (no such key) still parse.
    #[test]
    fn old_payload_without_sandbox_ok_deserializes() {
        let old = serde_json::json!({
            "agent_type": "claude",
            "installed": true,
            "version": "1.0",
            "login": {"state": "unknown"}
        });
        let parsed: AgentInstall = serde_json::from_value(old).unwrap();
        assert_eq!(parsed.sandbox_ok, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_figure_controls_are_typed_and_backward_compatible() {
        let legacy = concat!(
            r#"{"type":"figure","media_type":"application/vnd.rizzma.figure","#,
            r#""data":"/api/media/example","schema":3,"renderer_version":"1.11.0","#,
            r#""width_px":640,"height_px":480}"#
        );
        let parsed: PortalContent = serde_json::from_str(legacy).expect("legacy figure");
        let PortalContent::Figure {
            controls,
            controls_unsupported,
            ..
        } = parsed
        else {
            panic!("figure content");
        };
        assert!(controls.is_empty());
        assert!(!controls_unsupported);

        let control = PortableFigureControl {
            label: "wavelength".to_string(),
            min: 0.6,
            max: 3.0,
            default: 1.5,
            step: Some(0.1),
        };
        let encoded = serde_json::to_string(&control).expect("serialize control");
        let decoded: PortableFigureControl =
            serde_json::from_str(&encoded).expect("deserialize control");
        assert_eq!(decoded, control);
    }

    #[test]
    fn agent_login_status_defaults_to_unknown_and_round_trips() {
        // Older launcher omits `login` → must deserialize as Unknown, not a
        // false "signed out".
        let legacy = r#"{"agent_type":"claude","installed":true}"#;
        let probe: AgentInstall = serde_json::from_str(legacy).expect("legacy probe");
        assert_eq!(probe.login, AgentLoginStatus::Unknown);

        let signed_in = AgentLoginStatus::LoggedIn {
            label: Some("matt@exclosure.io".into()),
            plan: Some("max".into()),
            via: None,
        };
        let round: AgentLoginStatus =
            serde_json::from_str(&serde_json::to_string(&signed_in).unwrap()).unwrap();
        assert_eq!(round, signed_in);
    }

    #[test]
    fn login_presentable_round_trips_both_shapes() {
        for p in [
            LoginPresentable::AuthUrl {
                url: "https://claude.ai/oauth?x=1".into(),
            },
            LoginPresentable::DeviceCode {
                user_code: "ABCD-1234".into(),
                verification_url: "https://auth.openai.com/device".into(),
            },
        ] {
            let round: LoginPresentable =
                serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
            assert_eq!(round, p);
        }
    }

    #[test]
    fn login_outcome_pending_omits_nothing_load_bearing() {
        let pending = AgentLoginOutcome {
            done: false,
            success: false,
            message: None,
        };
        let round: AgentLoginOutcome =
            serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        assert_eq!(round, pending);
        assert!(!round.done);
    }

    #[test]
    fn session_mode_serde_and_default() {
        // Lowercase wire form round-trips.
        assert_eq!(
            serde_json::to_string(&SessionMode::Fresh).unwrap(),
            r#""fresh""#
        );
        assert_eq!(
            serde_json::to_string(&SessionMode::Continue).unwrap(),
            r#""continue""#
        );
        assert_eq!(
            serde_json::from_str::<SessionMode>(r#""continue""#).unwrap(),
            SessionMode::Continue
        );
        // Default is Fresh so omitted/older payloads keep today's behavior.
        assert_eq!(SessionMode::default(), SessionMode::Fresh);
        assert_eq!("fresh".parse::<SessionMode>().unwrap(), SessionMode::Fresh);
    }

    #[test]
    fn continuation_prompt_reason_defaults_to_limit_on_old_wire() {
        // Wire-compat: a payload from a pre-`reason` backend omits the field; it
        // must deserialize as a usage-limit card, not fail or render as overload.
        let json = r#"{"type":"continuationprompt","continuation_id":"11111111-1111-1111-1111-111111111111","reset_at":"2026-07-16T00:00:00Z","status":"pending","source_message":"hi"}"#;
        let parsed: PortalContent = serde_json::from_str(json).expect("deserialize");
        let PortalContent::ContinuationPrompt { reason, .. } = parsed else {
            panic!("expected ContinuationPrompt");
        };
        assert_eq!(reason, CONTINUATION_REASON_LIMIT);
    }

    #[test]
    fn continuation_prompt_reason_roundtrips_overloaded() {
        let msg = PortalMessage::continuation_prompt(
            uuid::Uuid::nil(),
            "2026-07-16T00:00:00Z".to_string(),
            "scheduled".to_string(),
            "src".to_string(),
            CONTINUATION_REASON_OVERLOADED.to_string(),
        );
        let json = serde_json::to_string(&msg).expect("serialize");
        let back: PortalMessage = serde_json::from_str(&json).expect("deserialize");
        let PortalContent::ContinuationPrompt { reason, .. } = &back.content[0] else {
            panic!("expected ContinuationPrompt");
        };
        assert_eq!(reason, CONTINUATION_REASON_OVERLOADED);
    }

    #[test]
    fn continuation_config_reason_defaults_to_limit_on_old_wire() {
        // Older launchers/backends omit `reason` on ContinuationConfig; default
        // to limit so the launcher keeps applying the usual reset skew.
        let json = r#"{"id":"11111111-1111-1111-1111-111111111111","session_id":"22222222-2222-2222-2222-222222222222","reset_at":"2026-07-16T00:00:00Z","prompt":"go"}"#;
        let cfg: ContinuationConfig = serde_json::from_str(json).expect("deserialize");
        assert_eq!(cfg.reason, CONTINUATION_REASON_LIMIT);
    }

    #[test]
    fn session_status_serialization() {
        assert_eq!(SessionStatus::Active.as_str(), "active");
        assert_eq!(SessionStatus::Inactive.as_str(), "inactive");
        assert_eq!(SessionStatus::Disconnected.as_str(), "disconnected");
        assert_eq!(SessionStatus::Replaced.as_str(), "replaced");

        let json = serde_json::to_string(&SessionStatus::Active).unwrap();
        assert_eq!(json, "\"active\"");

        let replaced: SessionStatus = serde_json::from_str("\"replaced\"").unwrap();
        assert_eq!(replaced, SessionStatus::Replaced);
    }

    #[test]
    fn agent_type_display_names_are_capitalized() {
        // `display_name` is the single source of truth for the human label;
        // it must stay the capitalized wire name for every variant.
        for agent in [
            AgentType::Claude,
            AgentType::Codex,
            AgentType::Muse,
            AgentType::Antigravity,
        ] {
            let wire = agent.as_str();
            let mut expected = String::from(&wire[..1].to_ascii_uppercase());
            expected.push_str(&wire[1..]);
            assert_eq!(agent.display_name(), expected);
        }
        assert_eq!(AgentType::Claude.display_name(), "Claude");
        assert_eq!(AgentType::Codex.display_name(), "Codex");
        assert_eq!(AgentType::Muse.display_name(), "Muse");
        assert_eq!(AgentType::Antigravity.display_name(), "Antigravity");
    }

    #[test]
    fn short_session_id_strips_dashes_and_caps_at_eight_hex_chars() {
        assert_eq!(
            short_session_id("12345678-0000-0000-0000-000000000000"),
            "12345678"
        );
        assert_eq!(short_session_id("abcdef123456"), "abcdef12");
    }

    #[test]
    fn short_uuid_matches_short_session_id_without_intermediate_string() {
        for raw in [
            "12345678-0000-0000-0000-000000000000",
            "abcdef12-3456-7890-abcd-ef1234567890",
            "00000000-0000-0000-0000-000000000000",
        ] {
            let id = Uuid::parse_str(raw).expect("valid uuid");
            assert_eq!(short_uuid(&id), short_session_id(raw));
            assert_eq!(short_uuid(&id).len(), SHORT_SESSION_ID_LEN);
        }
        assert_eq!(
            short_uuid(&Uuid::parse_str("12345678-0000-0000-0000-000000000000").expect("valid")),
            "12345678"
        );
    }

    #[test]
    fn short_session_id_passes_non_uuid_input_through_untouched() {
        // Slicing these to 8 chars could cut mid-token; the caller shows the
        // whole id instead.
        assert_eq!(short_session_id("abc"), "abc");
        assert_eq!(short_session_id("not-a-uuid!"), "not-a-uuid!");
    }

    #[test]
    fn normalize_uuid_prefix_trims_strips_dashes_and_lowercases() {
        assert_eq!(
            normalize_uuid_prefix("  abcdef12-0000  ").as_deref(),
            Some("abcdef120000")
        );
        assert_eq!(
            normalize_uuid_prefix("ABCDEF12").as_deref(),
            Some("abcdef12")
        );
    }

    #[test]
    fn normalize_uuid_prefix_rejects_empty_and_non_hex() {
        assert_eq!(normalize_uuid_prefix(""), None);
        assert_eq!(normalize_uuid_prefix("  --  "), None);
        // Inner whitespace survives the trim, so it fails the hex check.
        assert_eq!(normalize_uuid_prefix("ab cd"), None);
        assert_eq!(normalize_uuid_prefix("xyz"), None);
    }

    #[test]
    fn uuid_matches_prefix_accepts_dashed_uppercase_padded_prefix() {
        let id = Uuid::from_u128(0xabcdef12_0000_0000_0000_000000000000);
        assert!(uuid_matches_prefix(&id, "abcdef12"));
        assert!(uuid_matches_prefix(&id, "ABCDEF12-0000"));
        assert!(uuid_matches_prefix(&id, "  abcdef12  "));
        assert!(!uuid_matches_prefix(&id, "abcdef99"));
        assert!(!uuid_matches_prefix(&id, ""));
        assert!(!uuid_matches_prefix(&id, "xyz"));
    }

    #[test]
    fn agent_type_parse_or_default_tolerates_garbage() {
        // Every variant parses (case-insensitively); unknown/empty input
        // falls back to the default (Claude), matching the old
        // `parse().unwrap_or(_)` behavior at every DB read site.
        assert_eq!(AgentType::parse_or_default("claude"), AgentType::Claude);
        assert_eq!(AgentType::parse_or_default("codex"), AgentType::Codex);
        assert_eq!(AgentType::parse_or_default("muse"), AgentType::Muse);
        assert_eq!(AgentType::parse_or_default("Muse"), AgentType::Muse);
        assert_eq!(
            AgentType::parse_or_default("antigravity"),
            AgentType::Antigravity
        );
        assert_eq!(
            AgentType::parse_or_default("localharness"),
            AgentType::Antigravity
        );
        assert_eq!(AgentType::parse_or_default("bogus"), AgentType::Claude);
        assert_eq!(AgentType::parse_or_default(""), AgentType::Claude);
    }

    #[test]
    fn session_role_wire_and_capabilities() {
        assert_eq!(SessionRole::Owner.as_str(), "owner");
        assert_eq!(SessionRole::Editor.as_str(), "editor");
        assert_eq!(SessionRole::Viewer.as_str(), "viewer");

        assert!(SessionRole::Owner.can_manage_members());
        assert!(SessionRole::Owner.can_mutate());
        assert!(SessionRole::Editor.can_mutate());
        assert!(!SessionRole::Editor.can_manage_members());
        assert!(!SessionRole::Viewer.can_mutate());

        assert!(SessionRole::Editor.is_assignable_member_role());
        assert!(SessionRole::Viewer.is_assignable_member_role());
        assert!(!SessionRole::Owner.is_assignable_member_role());

        let json = serde_json::to_string(&SessionRole::Editor).unwrap();
        assert_eq!(json, "\"editor\"");
        assert_eq!(
            serde_json::from_str::<SessionRole>("\"owner\"").unwrap(),
            SessionRole::Owner
        );
        assert_eq!(
            " viewer ".parse::<SessionRole>().unwrap(),
            SessionRole::Viewer
        );

        // UI select parsing falls back to `unwrap_or_default()` — pin that the
        // default is Viewer so a bad option value can never escalate a role.
        assert_eq!(SessionRole::default(), SessionRole::Viewer);
    }

    #[test]
    fn agent_message_round_trips_to_agent_facing_text() {
        // This is the exact envelope→text conversion behind the inter-agent
        // raw-JSON render bug (#1123/#1124): a single AgentMessage content
        // becomes the bracketed "[message from …]" prefix the agent reads.
        let msg = PortalMessage::agent_message(
            "codex".to_string(),
            "12345678-0000-0000-0000-000000000000".to_string(),
            "hello there".to_string(),
        );
        let text = msg.agent_facing_text().expect("agent-facing text");
        assert!(text
            .starts_with("[message from codex 12345678-0000-0000-0000-000000000000]\nhello there"));
        assert!(text.contains("Reply to that agent, not the user."));
        assert!(text.contains("agent-portal message send 12345678 \"your reply\""));
    }

    #[test]
    fn non_agent_message_has_no_agent_facing_text() {
        // Plain text / image / reminder envelopes have no agent-facing form;
        // returning None keeps them on the normal display path.
        assert!(PortalMessage::text("just text".to_string())
            .agent_facing_text()
            .is_none());
        assert!(
            PortalMessage::reminder("title".to_string(), "body".to_string())
                .agent_facing_text()
                .is_none()
        );
    }

    #[test]
    fn multi_content_message_has_no_agent_facing_text() {
        // The match requires *exactly one* AgentMessage content; a mixed or
        // multi-block envelope must not be mistaken for an inter-agent message.
        let msg = PortalMessage::with_content(vec![
            PortalContent::AgentMessage {
                from_agent_type: "codex".to_string(),
                from_session_id: "id".to_string(),
                text: "a".to_string(),
            },
            PortalContent::Text {
                text: "trailing".to_string(),
            },
        ]);
        assert!(msg.agent_facing_text().is_none());
    }

    #[test]
    fn message_role_as_str_matches_serde_encoding() {
        let roles = [
            MessageRole::System,
            MessageRole::Assistant,
            MessageRole::User,
            MessageRole::Result,
            MessageRole::Error,
            MessageRole::Portal,
            MessageRole::Unknown,
        ];
        for role in roles {
            // Display / as_str must agree with the serde wire encoding.
            let json = serde_json::to_string(&role).unwrap();
            assert_eq!(json, format!("\"{}\"", role.as_str()));
            assert_eq!(role.to_string(), role.as_str());
            // from_type_str round-trips every known encoding.
            assert_eq!(MessageRole::from_type_str(role.as_str()), role);
        }
        // Unrecognized strings fall back to Unknown.
        assert_eq!(
            MessageRole::from_type_str("not-a-role"),
            MessageRole::Unknown
        );
        assert_eq!(MessageRole::from_type_str(""), MessageRole::Unknown);
    }

    #[test]
    fn portal_message_serializes_with_portal_tag() {
        let msg = PortalMessage::text("hello".to_string());
        let json = msg.to_json();
        assert_eq!(json["type"], "portal");
        assert_eq!(json["content"][0]["type"], "text");
        assert_eq!(json["content"][0]["text"], "hello");

        let custom = PortalMessage::with_content(vec![PortalContent::Reminder {
            title: "t".to_string(),
            body: "b".to_string(),
        }]);
        assert_eq!(custom.message_type, PortalMessage::MESSAGE_TYPE);
        assert_eq!(custom.to_json()["type"], "portal");
    }

    #[test]
    fn portal_agent_message_serializes_and_has_agent_facing_text() {
        let msg = PortalMessage::agent_message(
            "codex".to_string(),
            "12345678-0000-0000-0000-000000000000".to_string(),
            "hello from another agent".to_string(),
        );
        let json = msg.to_json();
        assert_eq!(json["type"], "portal");
        assert_eq!(json["content"][0]["type"], "agent_message");
        assert_eq!(json["content"][0]["from_agent_type"], "codex");
        assert_eq!(json["content"][0]["text"], "hello from another agent");
        let text = msg.agent_facing_text().expect("agent-facing text");
        assert!(text.starts_with(
            "[message from codex 12345678-0000-0000-0000-000000000000]\nhello from another agent"
        ));
        assert!(text.contains("agent-portal message send 12345678 \"your reply\""));
    }

    #[test]
    fn secret_drop_agent_text_contains_only_metadata() {
        let secret = "super-secret-token";
        let msg = PortalMessage::with_content(vec![PortalContent::SecretDrop {
            path: "/tmp/portal-drop-123".to_string(),
            file_size: secret.len() as u64,
        }]);
        let serialized = serde_json::to_string(&msg).unwrap();
        let agent_text = msg.agent_facing_text().unwrap();
        assert!(!serialized.contains(secret));
        assert!(!agent_text.contains(secret));
        assert!(agent_text.contains("/tmp/portal-drop-123"));
        assert!(agent_text.contains("without printing"));
    }

    #[test]
    fn compact_boundary_uses_sdk_summary_stats_aliases() {
        let json = serde_json::json!({
            "type": "system",
            "subtype": "compact_boundary",
            "session_id": "session-1",
            "compact_metadata": { "pre_tokens": 2000, "trigger": "auto" },
            "content": "summarized earlier context",
            "message_count": 7,
            "duration_ms": 1234
        });
        let output: ClaudeOutput = serde_json::from_value(json).unwrap();
        let ClaudeOutput::System(system) = output else {
            panic!("expected system output");
        };

        let compact = system.as_compact_boundary().expect("compact boundary");
        assert_eq!(
            compact.summary.as_deref(),
            Some("summarized earlier context")
        );
        assert_eq!(compact.leaf_message_count, Some(7));
        assert_eq!(compact.duration_ms, Some(1234));
    }
}

#[cfg(test)]
mod install_command_tests {
    use super::*;

    /// Claude uses Anthropic's native installer — per-user, bundles its own
    /// runtime — because `npm install -g` fails on stock hosts (node < 22
    /// and a root-owned global prefix). The args are static (no
    /// interpolation, no injection surface) and the whole line is rendered
    /// for the user to confirm before it runs.
    #[test]
    fn claude_install_is_the_native_installer_and_displays_verbatim() {
        let cmd = AgentType::Claude.install_command();
        assert_eq!(cmd.program, "bash");
        assert_eq!(
            cmd.display(),
            "bash -c curl -fsSL https://claude.ai/install.sh | bash"
        );
        assert!(
            cmd.display().contains("claude.ai/install.sh"),
            "the confirm modal must show the remote script being piped"
        );
    }

    /// Muse ships only an installer script at 0.1.0 — no npm/Homebrew
    /// package — so its install command is the same `bash -c` pattern.
    #[test]
    fn muse_install_is_the_vendor_script_and_displays_verbatim() {
        let cmd = AgentType::Muse.install_command();
        assert_eq!(cmd.program, "bash");
        assert_eq!(
            cmd.display(),
            "bash -c curl -fsSL https://dev.meta.ai/install.sh | bash"
        );
        assert!(
            cmd.display().contains("dev.meta.ai/install.sh"),
            "the confirm modal must show the remote script being piped"
        );
    }

    /// Codex stays on npm (no vendor curl installer; the package bundles a
    /// native binary) but installs per-user into `~/.local`, so it needs no
    /// root on hosts whose global npm prefix is root-owned. npm is spawned
    /// directly, and the displayed line is a runnable shell command.
    #[test]
    fn codex_installs_per_user_with_npm() {
        let cmd = AgentType::Codex.install_command();
        assert_eq!(cmd.program, "npm");
        assert_eq!(
            cmd.display(),
            "npm install -g --prefix ~/.local @openai/codex"
        );
    }

    /// Windows keeps npm's own per-user global prefix, which is on PATH; the
    /// other agents use the same command everywhere.
    #[test]
    fn windows_keeps_the_default_codex_prefix() {
        assert_eq!(
            AgentType::Codex.windows_install_command().display(),
            "npm install -g @openai/codex"
        );
        assert_eq!(
            AgentType::Claude.windows_install_command(),
            AgentType::Claude.install_command()
        );
    }

    #[test]
    fn antigravity_installs_localharness_from_python_wheel() {
        let cmd = AgentType::Antigravity.install_command();
        assert_eq!(cmd.program, "bash");
        assert!(cmd.display().contains("google-antigravity"));
        assert!(cmd.display().contains("localharness"));
    }
}

#[cfg(test)]
mod agent_type_parse_roundtrip {
    use super::*;

    /// The backend stores `agent_type` as a string and parses it back with
    /// `.parse().unwrap_or(Claude)` in nine places. If `"muse"` failed to
    /// parse, every muse session would silently be treated as Claude —
    /// a data-integrity bug with no error anywhere. This pins the round
    /// trip for every variant so adding one can't reintroduce that.
    #[test]
    fn every_agent_type_round_trips_through_its_string_form() {
        for agent in [
            AgentType::Claude,
            AgentType::Codex,
            AgentType::Muse,
            AgentType::Antigravity,
        ] {
            let s = agent.as_str();
            let parsed: AgentType = s.parse().unwrap_or_else(|_| {
                panic!("{s} must parse back; the backend's unwrap_or(Claude) would mask it")
            });
            assert_eq!(parsed, agent, "{s} round trip");
        }
    }
}

/// Launcher supports typed, host-local plugin management.
pub const LAUNCHER_CAPABILITY_PLUGINS: &str = "plugins.manage.v1";
