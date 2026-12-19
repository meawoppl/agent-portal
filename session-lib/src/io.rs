//! Cross-agent I/O command + event types used by the `Session<A>` lifecycle.
//!
//! These enums are deliberately the union of every agent backend's needs —
//! per-agent I/O tasks just ignore the variants they don't handle. See
//! `agent.rs` for the dispatch trait.

use shared::TurnMetrics;
use tokio::sync::oneshot;

use crate::adapter::{AgentOutput, PermissionDecision};
use crate::error::SessionError;

/// A failed delivery can be ambiguous, or definitively rejected before any
/// user input reached the agent. Only the latter may remove its durable queue
/// row; transport errors must remain replayable.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum InputDeliveryError {
    #[error("{0}")]
    Unknown(String),
    #[error("{0}")]
    RejectedBeforeSend(String),
}

impl From<String> for InputDeliveryError {
    fn from(message: String) -> Self {
        Self::Unknown(message)
    }
}
impl From<&str> for InputDeliveryError {
    fn from(message: &str) -> Self {
        Self::Unknown(message.to_string())
    }
}

pub type InputDeliveryResult = Result<(), InputDeliveryError>;

/// Neutral commands sent from `Session<A>` to the per-agent I/O task.
///
/// These carry no concrete-protocol types — each I/O task translates them into
/// its own wire form (Claude: `ClaudeInput` / `ControlResponse` to stdin;
/// Codex: `turn_start` / `respond` JSON-RPC). `Session` stays agent-neutral
/// (#1165 item 2, phase A slice 2).
pub enum IoCommand {
    /// Plain user input to forward to the agent.
    UserInput {
        /// The user-facing text. The I/O task wraps it in its protocol's
        /// user-message form.
        text: String,
        /// Optional per-turn reasoning effort override. Only agents whose
        /// native protocol supports this use it; others ignore it.
        reasoning_effort: Option<shared::ReasoningEffort>,
        delivered: Option<oneshot::Sender<InputDeliveryResult>>,
        /// Optional typed portal event to display in place of the user-facing
        /// text for this input (e.g. an inter-agent
        /// `PortalContent::AgentMessage`). Agent I/O tasks emit this verbatim
        /// as their synthetic echo so inter-agent messages render as the typed
        /// provenance card instead of a raw `[message from …]` / JSON user
        /// bubble.
        /// Boxed to keep this variant from dominating `IoCommand`'s size.
        display_event: Option<Box<serde_json::Value>>,
    },
    /// Response to a pending permission request. The I/O task serializes the
    /// neutral decision into its protocol form (Claude `ControlResponse`,
    /// Codex `accept`/`decline` approval).
    Permission {
        request_id: String,
        decision: PermissionDecision,
    },
    /// Interrupt the agent's in-flight turn. The I/O task serializes this into
    /// its protocol's cancel form (Claude: a wrapped `control_request`
    /// interrupt on stdin; Codex: `turn/interrupt`). A no-op when nothing is
    /// running.
    Interrupt,
    /// Ask the I/O task to flush durable state and end cleanly.
    ///
    /// Only agents that override [`crate::agent::Agent::graceful_stop_timeout`]
    /// should normally receive this; other tasks keep explicit arms so adding
    /// new commands stays a compile-time exercise.
    Shutdown { completed: oneshot::Sender<()> },
}

/// Events emitted from the per-agent I/O task back up to `Session<A>`.
pub enum IoEvent {
    /// The agent OS process has been spawned; carries its pid (when the
    /// platform exposes one). `Session` records it so `stop()` can signal the
    /// agent's process group directly rather than relying on `kill_on_drop`,
    /// which the SDK's detached-task ownership of the child defeats (#927).
    AgentStarted {
        pid: Option<u32>,
    },
    /// A neutral, already-classified output decision from the agent's I/O task.
    ///
    /// The per-agent I/O task runs its `AgentOutputClassifier` (Claude:
    /// `ClaudeAdapter`; Codex: `CodexClassifier`) and emits the resulting
    /// neutral [`AgentOutput`]s here, so `Session` never sees a concrete
    /// protocol type. `Session::next_event` maps each to a `SessionEvent`
    /// (`Visible` → `RawOutput`, `PermissionRequest` → `PermissionRequest`,
    /// `NotFound` → `SessionNotFound`, `Noop` → skip).
    Classified(AgentOutput),
    /// Raw JSON output forwarded directly — portal-reminder messages and the
    /// codex decode-failure / turn-failed frames the I/O task emits outside the
    /// classifier. Bypasses classification and is forwarded verbatim. (Normal
    /// agent output now flows through [`IoEvent::Classified`] for both backends.)
    RawOutput(serde_json::Value),
    /// A completed-turn performance metrics payload, ready for the proxy to
    /// ship to the backend as `ProxyToServer::TurnMetricsReport`. Emitted
    /// once per finalize by the agent-specific I/O task.
    TurnMetricsReady(Box<TurnMetrics>),
    /// Claude reported a hard session limit with a reset time. The proxy
    /// persists a one-shot continuation candidate via the backend.
    SessionLimitReached {
        session_id: uuid::Uuid,
        reset_at: String,
        source_message: String,
        prompt: String,
    },
    /// The codex io-task learned (or re-confirmed) the app-server thread
    /// id for this session — emitted exactly once per spawn after
    /// `thread_start` / `thread/resume` returns. The proxy persists the
    /// value into `ProxyConfig.directory_sessions[wd].codex_thread_id` so
    /// the next launch of the same session can pass it back through
    /// `SessionConfig.codex_thread_id` to drive `thread/resume`.
    CodexThreadId(String),
    Error(SessionError),
    Exited {
        code: i32,
    },
}

/// Events emitted by a `Session<A>` to its consumer.
#[derive(Debug)]
pub enum SessionEvent {
    /// User-visible agent output, as the original raw wire JSON.
    ///
    /// Both backends now arrive here: the per-agent I/O task classifies its
    /// native output and `Session` forwards each `AgentOutput::Visible` value
    /// verbatim. Agent-specific consumers (e.g. the Claude proxy edge, which
    /// re-parses for image/git handling and wiggum DONE detection) live outside
    /// `Session`, keyed on `agent_type` — `Session` stays neutral.
    RawOutput(serde_json::Value),

    /// The agent is requesting permission for a tool.
    ///
    /// `permission_suggestions` are the agent's wire JSON, verbatim; the proxy
    /// edge wraps them as [`shared::PermissionSuggestion`]s. Keeps `Session`
    /// free of concrete protocol types.
    PermissionRequest {
        request_id: String,
        tool_name: String,
        input: serde_json::Value,
        permission_suggestions: Vec<serde_json::Value>,
    },

    /// The agent withdrew a permission request; no response should be sent.
    PermissionCancelled { request_id: String },

    /// Session not found locally (e.g., when resuming an expired session).
    SessionNotFound,

    /// Agent process exited.
    Exited { code: i32 },

    /// Session encountered an error.
    Error(SessionError),

    /// A completed-turn performance metrics payload. The proxy forwards this
    /// to the backend as `ProxyToServer::TurnMetricsReport`. See PR-1
    /// design doc / `shared::TurnMetrics` for field semantics.
    TurnMetricsReady(Box<TurnMetrics>),

    /// Codex app-server thread id, surfaced by the codex io-task so the
    /// proxy can persist it. See `IoEvent::CodexThreadId`.
    CodexThreadId(String),

    /// Live-status agent output that must never be buffered or persisted.
    ///
    /// The agent-neutral sibling of [`SessionEvent::ToolProgress`]: same
    /// "stream it, never store it" contract, but with an opaque payload so
    /// backends whose live-status records are not tool heartbeats (muse's
    /// output deltas and task status) can use it. Carries its own
    /// `payload_type` inside the value.
    ///
    /// Deliberately NOT added to the replay buffer by `Session`.
    Ephemeral(serde_json::Value),

    /// Ephemeral tool-progress heartbeat for a long-running tool call.
    ///
    /// Deliberately NOT buffered into the replay buffer by `Session` (unlike
    /// `RawOutput`): heartbeats are live-status only and must never be
    /// persisted or replayed. The proxy forwards this on a typed side-channel
    /// (`ProxyToServer::ToolProgress`), mirroring how `TurnMetricsReady`
    /// bypasses the output buffer. See `crate::adapter::AgentOutput::ToolProgress`.
    ToolProgress {
        tool_use_id: String,
        parent_tool_use_id: Option<String>,
        tool_name: String,
        elapsed_time_seconds: f64,
        /// The `Task` sub-agent this progress belongs to, when there is one (#1474).
        subagent_type: Option<String>,
        /// Sub-agent retry state, present only mid-retry (#1474).
        subagent_retry: Option<shared::SubagentRetryStatus>,
    },

    /// Claude reported a hard session limit with a reset time.
    SessionLimitReached {
        session_id: uuid::Uuid,
        reset_at: String,
        source_message: String,
        prompt: String,
    },
}

/// Response to a permission request.
#[derive(Debug, Clone, Default)]
pub struct PermissionResponse {
    pub human_decision: Option<shared::HumanDecision>,
    /// Whether to allow the tool use.
    pub allow: bool,
    /// Optional modified input (for edit suggestions).
    pub input: Option<serde_json::Value>,
    /// Suggestions the user chose to remember ("always allow"), returned to
    /// the agent verbatim as its permission updates.
    pub permissions: Vec<shared::PermissionSuggestion>,
    /// Reason for denial (if allow is false).
    pub reason: Option<String>,
}

impl PermissionResponse {
    /// Create an allow response.
    pub fn allow() -> Self {
        Self {
            human_decision: None,
            allow: true,
            input: None,
            permissions: vec![],
            reason: None,
        }
    }

    /// Create an allow response with modified input.
    pub fn allow_with_input(input: serde_json::Value) -> Self {
        Self {
            human_decision: None,
            allow: true,
            input: Some(input),
            permissions: vec![],
            reason: None,
        }
    }

    /// Create an allow response with permissions to remember.
    pub fn allow_and_remember(permissions: Vec<shared::PermissionSuggestion>) -> Self {
        Self {
            human_decision: None,
            allow: true,
            input: None,
            permissions,
            reason: None,
        }
    }

    /// Create an allow response with input and permissions to remember.
    pub fn allow_with_input_and_remember(
        input: serde_json::Value,
        permissions: Vec<shared::PermissionSuggestion>,
    ) -> Self {
        Self {
            human_decision: None,
            allow: true,
            input: Some(input),
            permissions,
            reason: None,
        }
    }

    /// Create a deny response.
    pub fn deny() -> Self {
        Self::default()
    }

    /// Create a deny response with a reason.
    pub fn deny_with_reason(reason: impl Into<String>) -> Self {
        Self {
            human_decision: None,
            allow: false,
            input: None,
            permissions: vec![],
            reason: Some(reason.into()),
        }
    }
}
