use serde::{Deserialize, Serialize};
use uuid::Uuid;
use ws_bridge::WsEndpoint;

use super::types::{
    FileUploadChunkFields, FileUploadResultFields, FileUploadStartFields, PermissionResponseFields,
    RegisterFields, SubagentRetryStatus,
};
use crate::api::ProgressBar;
use crate::{
    AgentType, PermissionSuggestion, ReasoningEffort, SendMode, SessionCost, SessionStatus,
    TurnMetrics,
};

/// Stages a user input passes through end to end, named by **transport fact**
/// (not implied model semantics) so the UI never claims "the model has it"
/// before it does. The frontend may relabel for display (e.g. `ProxyReceived`
/// → "At local proxy", `AgentAccepted` → "In agent stream"). Carried on
/// [`ServerToClient::InputProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeliveryStage {
    /// Backend accepted the WebSocket input frame.
    ServerReceived,
    /// Proxy/launcher received the sequenced input from the backend.
    ProxyReceived,
    /// Delivered into the agent's stream (stdin write for Claude / turn start
    /// for Codex). The optimistic "pending" row clears at this stage.
    AgentAccepted,
    /// Delivery failed; `InputProgress.message` carries the reason.
    Failed,
}

/// Who produced a message. A single sum type — exactly one of human / agent /
/// portal — rather than independent `sender` + `origin` optionals that could
/// (illegally) both be set or disagree. `None` on [`PortalMeta`] means "this
/// session's own agent output" (the common assistant-message case), which
/// needs no attribution chip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageSource {
    /// A human user via the web client. Drives the per-message sender label on
    /// multi-member sessions.
    Human { account_id: Uuid, name: String },
    /// Another agent session (inter-agent message) — drives the
    /// "Message from Codex (…)" card.
    Agent {
        session_id: Uuid,
        agent_type: String,
    },
    /// The portal itself: continuation prompts, reminders, system notices.
    Portal,
}

/// Portal-side presentation/provenance metadata for a rendered message.
///
/// Carried as a typed **sibling** of the raw agent `content`, never merged into
/// it. This is the structured replacement for the historical `_origin` /
/// `_sender` / `_created_at` / `_delivery_*` keys that were flattened into the
/// agent JSON blob on every delivery path and read back by string key — a
/// convention with no compile-time enforcement that silently dropped
/// attribution when any one injection site drifted (see
/// `docs/PORTAL_META_SIDECAR.md`). The `_`-key injection has been fully removed;
/// every field is optional + `serde(default)` for wire-compat across versions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalMeta {
    /// Durable database row identity. Absent on optimistic or live-only frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    /// Server-assigned persisted-row timestamp (ISO-8601 µs); the frontend's
    /// reconnect-replay watermark. `Option` because optimistic (pre-persist)
    /// rows and non-DB broadcast paths have no server timestamp yet — a
    /// client-clock sentinel would reintroduce the #784 skew bug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Original record clock for presentation only. Never a reconnect watermark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_created_at: Option<String>,
    /// Who produced the message. `Option` (= this session's own agent output)
    /// rather than per-source flags — the sum type makes "human XOR agent XOR
    /// portal" structural. Folds the old `sender` + `origin` into one field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MessageSource>,
    /// Optimistic-send delivery tracking. `Option` because only browser-sent,
    /// tracked inputs have it; once present the id + stage are guaranteed (see
    /// [`DeliveryMeta`]). Frontend-owned — the backend leaves this `None` (it
    /// does not persist per-message delivery state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryMeta>,
}

/// Frontend-owned optimistic-send delivery state for a tracked input. Grouped
/// so the invariant "a tracked send always has a `client_msg_id`" is
/// structural rather than four independently-`Option` fields that could drift
/// into nonsensical combinations (a stage with no id, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryMeta {
    /// Browser-assigned id correlating this row with its delivery stages.
    pub client_msg_id: Uuid,
    /// Latest stage reached. `None` ⇒ submitted locally, awaiting the first
    /// server ack (`ServerReceived`). Non-`None` once stages start arriving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<InputDeliveryStage>,
    /// Failure detail (only when `stage == Some(Failed)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// At `ServerReceived`: durably queued while the agent is offline (see
    /// `ServerToClient::InputProgress::queued`). Cleared by any later stage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
}

impl DeliveryMeta {
    /// Whether the optimistic row should still render as "pending" — derived
    /// from the stage rather than stored, so it can never disagree with it.
    pub fn pending(&self) -> bool {
        !matches!(
            self.stage,
            Some(InputDeliveryStage::AgentAccepted | InputDeliveryStage::Failed)
        )
    }
}

/// One historical message in a [`ServerToClient::HistoryBatch`]: the **raw**
/// agent `content` plus its typed [`PortalMeta`] sidecar. Replaces the former
/// parallel `messages` + `message_meta` vectors — index-aligned vectors can
/// silently drift, whereas a wrapper makes "content carries its meta"
/// structural (see #1139 / `docs/PORTAL_META_SIDECAR.md`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Raw stored content JSON (no portal metadata mixed in).
    pub content: serde_json::Value,
    /// Typed portal sidecar (attribution/timestamp); `None` when the row has no
    /// portal metadata (e.g. the session's own agent output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<PortalMeta>,
}

pub struct ClientEndpoint;

impl WsEndpoint for ClientEndpoint {
    const PATH: &'static str = "/ws/client";
    type ServerMsg = ServerToClient;
    type ClientMsg = ClientToServer;
}

/// Messages the frontend sends to the backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientToServer {
    /// Correlated account-level operation (not bound to a session).
    Dashboard {
        request_id: Uuid,
        request: crate::api::DashboardRequest,
    },
    /// Negotiate before exposing any browser mutation sender.
    Hello {
        protocol_version: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
    },

    /// Open a session stream on a socket that negotiated session subscriptions.
    Subscribe {
        subscription_id: Uuid,
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_after: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resuming: bool,
    },
    Unsubscribe {
        subscription_id: Uuid,
    },
    /// Only session-scoped commands can be sent inside this envelope.
    Session {
        subscription_id: Uuid,
        message: Box<ClientToServer>,
    },

    /// Register to receive updates for a session
    Register(RegisterFields),

    /// User sends input to the agent.
    #[serde(rename = "ClaudeInput")]
    AgentInput {
        content: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        send_mode: Option<SendMode>,
        /// Optional per-turn reasoning effort override. `None` inherits the
        /// session/model default and keeps legacy clients byte-compatible.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<ReasoningEffort>,
        /// Browser-assigned correlation id for delivery tracking. The backend
        /// echoes it on every `ServerToClient::InputProgress` so the frontend
        /// can advance the matching optimistic row through its delivery stages.
        /// `None` from older clients (and the legacy content-reconciliation
        /// path still covers those).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_msg_id: Option<Uuid>,
    },

    /// User's permission decision
    PermissionResponse(PermissionResponseFields),

    /// A separate frame keeps older peers from interpreting an unverified
    /// managed answer as an ordinary approval.
    ManagedPermissionResponse {
        request_id: String,
        decision: super::HumanDecision,
    },

    /// Start a chunked file upload
    FileUploadStart(FileUploadStartFields),

    /// A single chunk of a file upload
    FileUploadChunk(FileUploadChunkFields),

    /// Interrupt the current Claude response
    Interrupt,

    /// Schedule a one-shot continuation that was detected by the proxy after
    /// Claude reported a hard session limit.
    ScheduleLimitContinuation {
        continuation_id: Uuid,
    },
}

/// Messages the backend sends to the frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerToClient {
    DashboardResult {
        request_id: Uuid,
        result: Result<crate::api::DashboardResponse, crate::api::DashboardError>,
    },
    /// Explicit result of browser protocol negotiation. Failure closes the socket.
    HelloAck {
        protocol_version: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
        success: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Registration result. An error affects only the requested subscription.
    Subscribed {
        subscription_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Session {
        subscription_id: Uuid,
        message: Box<ServerToClient>,
    },
    SubscriptionEnded {
        subscription_id: Uuid,
        reason: String,
    },

    /// Output from Claude Code.
    #[serde(rename = "ClaudeOutput")]
    AgentOutput {
        /// Raw agent JSON, untouched — all portal metadata rides in `meta`.
        content: serde_json::Value,
        /// Which agent's wire format the `content` JSON came from.
        ///
        /// Mirrors the per-message `agent_type` tag on the proxy → backend
        /// `ProxyToServer::ClaudeOutput` / `SequencedOutput` so the live
        /// broadcast can be tagged the same way as the historical-read path
        /// (`MessageWithSender` → `Message.agent_type`). Without it the
        /// frontend can only learn an in-flight message's agent_type by
        /// reloading history. `#[serde(default)]` keeps older clients
        /// (and any hand-rolled JSON) parseable; new code MUST set it.
        #[serde(default)]
        agent_type: AgentType,
        /// Typed portal sidecar: attribution (`source`), server `created_at`
        /// (the reconnect-replay watermark, closes #784), and frontend-owned
        /// delivery state. Replaces the former flat `sender_*` / `created_at` /
        /// `origin` fields and the `_`-key injection (see
        /// `docs/PORTAL_META_SIDECAR.md`). `Option`/`default` keeps the rare
        /// no-DB broadcast paths and old-wire frames parseable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<PortalMeta>,
    },

    /// Batch of historical messages for replay.
    ///
    /// Each entry in `messages` is the **raw** stored content JSON (no portal
    /// metadata mixed in). All attribution/timestamp rides in the index-aligned
    /// `message_meta`. `last_created_at` is the timestamp of the latest message
    /// in this batch (or `None` for an empty batch); the frontend uses it
    /// directly as its reconnect-replay watermark. Both `message_meta` and
    /// `last_created_at` default to absent for wire-compat with older backends.
    HistoryBatch {
        /// Each entry is the raw content + its typed [`PortalMeta`] sidecar.
        /// (Replaced the former parallel `messages`/`message_meta` vectors — see
        /// [`HistoryEntry`]. A protocol bump, gated on the frontend reading the
        /// new shape; old cached bundles need a refresh.) `#[serde(default)]` so
        /// a pre-bump frame (which carried `messages`) degrades to an empty
        /// batch rather than failing the whole frame to parse.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        entries: Vec<HistoryEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_created_at: Option<String>,
        /// This is the first batch of a replacement window after a large gap.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Last batch in this subscription's replay (including an empty replay).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replay_complete: bool,
    },

    /// Delivery-progress update for a previously-sent `AgentInput`, keyed by
    /// its browser-assigned `client_msg_id`. The frontend advances the matching
    /// optimistic row through its stages and keeps it "pending"-styled until
    /// `AgentAccepted` (the message is in the agent's stream). See
    /// [`InputDeliveryStage`].
    InputProgress {
        client_msg_id: Uuid,
        stage: InputDeliveryStage,
        /// Populated for `Failed` (the delivery error), absent otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// With `ServerReceived`: the agent is offline and the input was
        /// durably stored (sequence allocated and persisted), so it is sent
        /// when the agent reconnects. A client that predates this ignores it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queued: bool,
    },

    /// The agent withdrew this request. Clear only the matching prompt.
    PermissionCancelled { request_id: String },

    /// Permission request from Claude (tool wants to execute)
    PermissionRequest {
        request_id: String,
        tool_name: String,
        input: serde_json::Value,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        permission_suggestions: Vec<PermissionSuggestion>,
    },

    /// Error message
    Error { message: String },

    /// Terminal outcome of a chunked file upload (#939 phase 4). Relayed
    /// from the proxy (or synthesized by the backend for failures it can
    /// detect itself); the client withholds the prompt referencing the
    /// file until every named upload commits.
    FileUploadResult(FileUploadResultFields),

    /// Session metadata changed
    SessionUpdate {
        session_id: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        git_branch: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        pr_url: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        repo_url: Option<String>,
        /// All open PRs in the repo, sorted by number.
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        open_prs: Vec<crate::PrRef>,
    },

    /// User spend data update
    UserSpendUpdate {
        total_spend_usd: f64,
        session_costs: Vec<SessionCost>,
    },

    /// The user's launcher set changed (connected, disconnected, or
    /// evicted). Push signal for the #710 live-dashboard direction: clients
    /// refetch `GET /api/launchers` instead of waiting for a page refresh.
    LaunchersChanged,

    /// The authorized session list for this user should be fetched again.
    SessionListChanged,

    /// This user's complete attention snapshot, the same rows as
    /// `GET /api/session-attention`. Sent when it changes and after every
    /// `Hello`, only to sockets that advertised
    /// `CLIENT_CAPABILITY_SESSION_ATTENTION`. One backend task sends every
    /// snapshot, so a socket receives them in the order they were taken.
    SessionAttention {
        sessions: Vec<crate::api::SessionAttention>,
    },

    /// This user's working groups (membership or a lane status line) changed;
    /// fetch `GET /api/groups` again. Sent only to sockets that advertised
    /// `CLIENT_CAPABILITY_WORKING_GROUPS`.
    WorkingGroupsChanged,

    /// Server is shutting down
    ServerShutdown {
        reason: String,
        reconnect_delay_ms: u64,
    },

    /// Session status changed
    SessionStatus { status: SessionStatus },

    /// Status update for a one-shot hard-limit continuation action card.
    ContinuationStatus {
        continuation_id: Uuid,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },

    /// Launch session result (forwarded from launcher)
    LaunchSessionResult {
        request_id: Uuid,
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// A session's agent is not running. To the launcher's owner: its proxy
    /// exited, with the launcher's classification in `reason`. To the
    /// session's other members, the bare form (no `exit_code`, no `reason`):
    /// the session went disconnected, after an exit or a launch that never
    /// ran, so refetch the session list. Members never learn why.
    SessionExited {
        session_id: Uuid,
        exit_code: Option<i32>,
        /// Omitted, never null, in the bare form and from older backends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<super::launcher::SessionExitReason>,
    },

    /// Per-turn performance metrics row saved by the backend (PR 1 of N).
    ///
    /// Broadcast to all web clients on the matching session immediately
    /// after the row is inserted, so live dashboards can update without a
    /// page refresh. Frontend rendering ships in a follow-up PR; current
    /// frontends silently ignore the frame.
    ///
    /// Boxed to keep the rest of the enum compact — see
    /// `ProxyToServer::TurnMetricsReport` for the same rationale.
    TurnMetrics(Box<TurnMetrics>),

    /// The session's port-forward set changed (agent registered or revoked a
    /// forward, or a forward died with the session). Frontends refetch
    /// `GET /api/sessions/{id}/forwards`; `open_preview` is only an ephemeral
    /// UI hint, never a second source of forward metadata.
    ForwardsChanged {
        session_id: Uuid,
        /// Open the session's embedded HTTP surface after the refetch. Set
        /// only for an explicit forward registration, never for health,
        /// reconnect, visibility, or revoke updates.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        open_preview: bool,
    },

    /// The durable work queue changed outside this web client, usually because
    /// a forwarded plugin surface submitted an annotation through
    /// `POST /__portal/edit-stack`.
    EditStackUpdated {
        session_id: Uuid,
        items: Vec<crate::api::EditStackItem>,
    },

    /// Ephemeral live tool-progress heartbeat, fanned out from
    /// `ProxyToServer::ToolProgress`. Purely a live-status signal: never
    /// persisted, never part of `HistoryBatch`, so it carries no `created_at`
    /// / `PortalMeta`. The frontend keys a per-session "active tool" strip by
    /// the running tool's id (derived from `parent_tool_use_id` / `tool_use_id`)
    /// and clears the entry when the tool's result arrives or the turn ends. A
    /// client that never sees it (offline during the tool call) loses nothing.
    ToolProgress {
        tool_use_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_use_id: Option<String>,
        tool_name: String,
        elapsed_time_seconds: f64,
        /// Which `Task` sub-agent is running, when this progress belongs to one
        /// (#1474). Drives the sub-agent label on the live tool pill.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
        /// Present only while the sub-agent is retrying (#1474); drives the
        /// "retrying n/m" badge.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent_retry: Option<SubagentRetryStatus>,
    },

    /// Neutral ephemeral live-status, fanned out from
    /// [`ProxyToServer::Ephemeral`]. Same live-only contract as
    /// [`ServerToClient::ToolProgress`]: never persisted, never part of
    /// `HistoryBatch`, no `created_at` / `PortalMeta`. Carries the opaque
    /// per-frame `payload` (e.g. a muse journal record) for the frontend to
    /// render as transient live status and drop at turn end. A client offline
    /// during the frame loses nothing.
    Ephemeral { payload: serde_json::Value },

    /// The session's complete set of agent-driven progress bars
    /// (`agent-portal progress`). A full snapshot rather than a delta, so it is
    /// also what a client receives on connect; an empty list clears every bar.
    /// Live-only like [`ServerToClient::ToolProgress`]: never persisted, never
    /// part of `HistoryBatch`.
    AgentProgress { bars: Vec<ProgressBar> },

    /// The completion fraction a session's rail pill shows for its agent
    /// progress bars (see [`crate::api::pill_fraction`]), fanned out on every
    /// member's user channel so the dashboard rail needs no per-session
    /// socket. `None` clears the pill fill. Live-only like
    /// [`ServerToClient::AgentProgress`]; sent when the whole-percent value
    /// changes, and replayed when a user client connects.
    SessionProgress {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fraction: Option<f32>,
    },

    /// Drop every rail-pill fill the client holds. Sent first when a user
    /// client connects, followed by a [`ServerToClient::SessionProgress`] for
    /// each session that still has one: the client's state survives its
    /// reconnect loop, so without this boundary a fill learned before a drop
    /// would outlive a bar that expired (or a backend that restarted) while it
    /// was away.
    SessionProgressReset,

    /// Resource usage of the portal services serving this user: the backend
    /// plus each connected launcher. Sent on connect, every few seconds, and
    /// whenever a launcher reports; the list is the complete current table.
    ServiceStatsUpdate { services: Vec<crate::ServiceStats> },
}
