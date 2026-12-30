//! Session listing, resolution, membership, message and agent-messaging types.

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SessionInfo, SessionRole};

/// Response from GET /api/sessions — sessions visible to the current user.
///
/// Wire shape matches the legacy `SessionListResponse` in
/// `backend/src/handlers/sessions.rs`. Each entry is a `SessionInfo`
/// (the existing shared type — wire-compatible with the backend's
/// `SessionWithRole` flatten projection of `Session` + `my_role`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionsResponse {
    #[serde(default)]
    pub sessions: Vec<SessionInfo>,
}

/// Portal display names use the existing VARCHAR(255) column's character limit.
pub const MAX_SESSION_NAME_CHARS: usize = 255;

/// Normalize a display name consistently in the browser and at the API boundary.
pub fn validate_session_name(name: &str) -> Result<&str, &'static str> {
    if name.chars().any(char::is_control) {
        return Err("Session names cannot contain control characters");
    }
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a session name");
    }
    if name.chars().count() > MAX_SESSION_NAME_CHARS {
        return Err("Session names must be 255 characters or fewer");
    }
    Ok(name)
}

/// PATCH /api/sessions/{id}/name. Renames the Portal label, not the native thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameSessionRequest {
    pub session_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameSessionResponse {
    pub session_id: Uuid,
    pub session_name: String,
}

/// PATCH /api/sessions/{id}/model. Saves the model the session launches
/// with; a running session restarts on it and keeps its conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSessionModelRequest {
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSessionModelResponse {
    pub session_id: Uuid,
    pub model: String,
    /// The session was running and is restarting on the new model.
    pub restarting: bool,
}

/// Request from a proxy before it spawns the agent process. The backend uses
/// this to choose the latest resumable session for the authenticated user and
/// local machine/path, so clients don't need to persist directory -> session_id
/// as the source of truth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveProxySessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    pub working_directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default)]
    pub agent_type: crate::AgentType,
}

/// Response from `POST /api/proxy/resolve-session`. `session_id == None`
/// means the backend has no matching resumable session and the proxy should
/// allocate a fresh UUID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveProxySessionResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
}

/// One member of a shared session.
///
/// Wire shape matches the legacy `SessionMemberInfo` in
/// `backend/src/handlers/sessions.rs` — `created_at` serializes as the naive
/// ISO timestamp chrono emits for `NaiveDateTime` (the frontend's old
/// `MemberInfo` copy silently dropped this field).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMemberInfo {
    pub user_id: Uuid,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub role: SessionRole,
    pub created_at: NaiveDateTime,
}

/// Response from GET /api/sessions/:id/members.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMembersResponse {
    #[serde(default)]
    pub members: Vec<SessionMemberInfo>,
}

/// Response envelope for listing messages.
///
/// Generic over the message element type because the two sides project the
/// row differently: the backend serializes a flattened Diesel `Message` model
/// (+ optional `sender_name`), while the frontend deserializes its lenient
/// `MessageData` view. The envelope shape (`messages` + `total`) is the
/// shared wire contract.
///
/// `total` is the page length (post-#788 it reflects what was actually
/// returned, not the session-wide row count). The wire field stays `total`
/// for backward compatibility with older clients that might key off it (the
/// current frontend ignores this field).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessagesListResponse<T> {
    pub messages: Vec<T>,
    #[serde(default)]
    pub total: i64,
}

// ---- Session edit stack -----------------------------------------------------

/// Captured image payload for an edit-stack item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EditStackImageInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_url: Option<String>,
}

/// One annotation supplied by a surface. It may be text-only, image-only, or
/// both. `context` is deliberately loose JSON so plugins can attach domain
/// coordinates, view names, slide numbers, waveform cursors, etc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EditStackItemInput {
    /// Client-chosen item id. Resubmitting an id already queued in the
    /// session adds nothing, so a retry after a lost response cannot
    /// duplicate the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<EditStackImageInput>,
    /// Alias for simple producers that do not want an `image` object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_data_url: Option<String>,
}

/// Body for edit-stack submissions. Forwarded surfaces post this shape to
/// `POST /__portal/edit-stack`; Portal UI and agent tooling use the
/// session-scoped REST endpoints directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CreateEditStackRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
    #[serde(default)]
    pub items: Vec<EditStackItemInput>,
}

/// Body for `PATCH /api/sessions/{id}/edit-stack/{item_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEditStackItemRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_client_msg_id: Option<Uuid>,
}

/// One durable edit-stack item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditStackItem {
    pub id: Uuid,
    pub session_id: Uuid,
    pub created_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_name: Option<String>,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    /// The captured image inline. List payloads carry it only for `pending`
    /// items (the dashboard composes those into the agent's prompt itself);
    /// every other item points at [`Self::image_url`] instead, so a session
    /// with a long annotation history is not re-sent in full on each change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_data_url: Option<String>,
    /// `GET /api/sessions/{id}/edit-stack/{item_id}/image`, present whenever
    /// the item has a captured image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_client_msg_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EditStackResponse {
    #[serde(default)]
    pub items: Vec<EditStackItem>,
}

// ---- Inter-agent messaging --------------------------------------------------

/// Live agent activity, separate from the persisted session lifecycle
/// `status`. This is what peer agents use to decide whether another session is
/// free, actively working, or temporarily rate-limited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionActivityState {
    #[default]
    Idle,
    Busy,
    Throttled,
}

impl SessionActivityState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Busy => "busy",
            Self::Throttled => "throttled",
        }
    }

    /// Mid-turn: working, or waiting out a rate limit before working again.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Busy | Self::Throttled)
    }
}

/// One of the caller's sessions, as listed for the agent-messaging page/API
/// and mobile status surfaces (`GET /api/agent/sessions`). A lightweight
/// summary — enough to pick a recipient or render a widget row — not the
/// full `SessionInfo`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionInfo {
    pub id: Uuid,
    pub session_name: String,
    pub working_directory: String,
    pub agent_type: String,
    pub status: String,
    pub hostname: String,
    /// Full last-observed model identifier. `None` before the first turn that
    /// reports one; callers fall back to `agent_type`.
    #[serde(default)]
    pub model: Option<String>,
    /// Live proxy presence, independent of the eventually-consistent database
    /// status string retained above for wire compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected: Option<bool>,
    /// Live activity state derived from the latest significant transcript
    /// event. Absent when talking to older backends; callers can fall back to
    /// the legacy `busy` boolean.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<SessionActivityState>,
    /// True while the latest significant transcript event belongs to an
    /// in-progress turn. Legacy field retained for older clients; prefer
    /// `state` for new status surfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    /// True when the session has a pending permission request waiting on the
    /// user — the "agent is blocked on you" signal mobile widgets surface.
    #[serde(default)]
    pub awaiting_permission: bool,
    /// RFC3339 UTC timestamp of the session's last activity. Empty when the
    /// backend predates this field (`serde(default)`).
    #[serde(default)]
    pub last_activity: String,
}

/// Response for `GET /api/agent/sessions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionsResponse {
    #[serde(default)]
    pub sessions: Vec<AgentSessionInfo>,
}

/// One summarized transcript entry in a peek (#1406). Deliberately compact:
/// peeks feed *agent context windows*, so `summary` is a single line hard-capped
/// server-side — never a raw wire-JSON dump.
///
/// A `thinking` entry can stand for a run of consecutive thinking rows
/// (`thinking × N`). It carries the `id` and `created_at` of the run's newest
/// row, and the run depends on the peek window, so the same `id` can come back
/// with a different summary under another `limit` or `since`. Treat entries as
/// a recent-activity snapshot, not immutable raw messages or a pagination key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeekMessage {
    pub id: Uuid,
    /// Durable message role (`user`, `assistant`, `result`, `portal`, …).
    pub role: String,
    /// RFC3339 UTC timestamp.
    pub created_at: String,
    /// Single-line human summary of the message content.
    pub summary: String,
    /// Coarse content class (`text`, `tool_use`, `tool_result`, `thinking`,
    /// `image`, `turn_end`, `system`, `unknown`, …) so programmatic consumers
    /// can filter without re-parsing summaries.
    pub kind: String,
}

/// Response for `GET /api/agent/sessions/{id}/messages` — a read-only glance
/// at a peer session's recent activity (#1406).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeekMessagesResponse {
    /// Status header for the peeked session (same shape as the list endpoint).
    pub session: AgentSessionInfo,
    /// Newest pending permission's tool name, when the session is waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_tool_name: Option<String>,
    /// Oldest → newest, at most the clamped `limit`.
    #[serde(default)]
    pub messages: Vec<PeekMessage>,
    /// Total durable messages retained for the session (for "showing N of M").
    #[serde(default)]
    pub total_messages: i64,
}

/// Body for `POST /api/agent/sessions/{id}/message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendAgentMessageRequest {
    pub message: String,
    /// Sender's session id, when sent by an agent (the `agent-portal message
    /// send` CLI fills this from `$PORTAL_SESSION_ID`). Drives the recipient's
    /// attribution bumper. Absent for the human web page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// Response for `POST /api/agent/sessions/{id}/message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendAgentMessageResponse {
    /// True if a live proxy received it; false means it was queued for the
    /// session's next reconnect.
    pub delivered: bool,
    /// True if the backend persisted a pending-input row for replay on proxy
    /// reconnect. If false and `delivered` is also false, the sender should
    /// treat the message as not replay-safe.
    #[serde(default)]
    pub persisted: bool,
    /// The input sequence number assigned to the injected message.
    pub seq: i64,
    /// Number of pending input rows for this session after this send.
    #[serde(default)]
    pub pending_inputs: usize,
}

/// Response for `POST /api/agent/sessions/{id}/media` — the `agent-portal show`
/// CLI displays media in a session's transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowMediaResponse {
    /// Portal-owned media identity, distinct from an agent provider file id.
    /// Optional so clients also accept responses from older backends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_id: Option<Uuid>,
    /// The recipient session's display name, for the CLI confirmation line.
    pub session_name: String,
    /// The stored media's declared content type (e.g. `image/png`, `video/mp4`).
    pub content_type: String,
    /// True if the backend durably persisted the transcript row (so it replays
    /// on reconnect). Broadcast to any live web clients is best-effort.
    #[serde(default)]
    pub persisted: bool,
}

/// Request for `POST /api/agent/sessions/{id}/document` — `agent-portal show
/// <file>.md` displays a Markdown document in a session's transcript. The CLI
/// reads the file and sends it here directly, so the text never passes
/// through the agent's own context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowDocumentRequest {
    pub markdown: String,
    /// The file name as given to `show`, shown in the card header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    /// Optional heading shown instead of the file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Start the card folded to its header.
    #[serde(default)]
    pub collapsed: bool,
}

/// Response for `POST /api/agent/sessions/{id}/document`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowDocumentResponse {
    /// The recipient session's display name, for the CLI confirmation line.
    pub session_name: String,
    /// True if the backend durably persisted the transcript row.
    pub persisted: bool,
}

/// Largest Markdown document `agent-portal show` accepts, in bytes. Both the
/// CLI (before reading it into a request) and the backend enforce it.
pub const MAX_SHOW_DOCUMENT_BYTES: usize = 256 * 1024;

#[cfg(test)]
mod agent_session_wire_tests {
    use super::*;

    /// "Active" is one rule for `message list`'s busy flag and the Computers
    /// tab's count: a rate-limited session is still mid-turn.
    #[test]
    fn busy_and_throttled_count_as_active() {
        assert!(SessionActivityState::Busy.is_active());
        assert!(SessionActivityState::Throttled.is_active());
        assert!(!SessionActivityState::Idle.is_active());
    }

    /// Widget/CLI consumers must be able to parse responses from backends
    /// that predate the status-surface fields: absent `awaiting_permission`
    /// and `last_activity` fall back to defaults rather than failing.
    #[test]
    fn agent_session_info_defaults_missing_status_fields() {
        let old_wire = r#"{
            "id": "00000000-0000-0000-0000-000000000001",
            "session_name": "s",
            "working_directory": "/w",
            "agent_type": "claude",
            "status": "active",
            "hostname": "h"
        }"#;
        let parsed: AgentSessionInfo = serde_json::from_str(old_wire).unwrap();
        assert_eq!(parsed.state, None);
        assert!(!parsed.awaiting_permission);
        assert!(parsed.last_activity.is_empty());
    }

    #[test]
    fn session_activity_state_serializes_as_lowercase_wire_values() {
        assert_eq!(
            serde_json::to_string(&SessionActivityState::Throttled).unwrap(),
            r#""throttled""#
        );
    }
}

#[cfg(test)]
mod show_media_compatibility_tests {
    #[test]
    fn older_upload_response_without_media_identity_still_decodes() {
        let response: super::ShowMediaResponse = serde_json::from_str(
            r#"{"session_name":"test","content_type":"image/png","persisted":true}"#,
        )
        .unwrap();
        assert!(response.persisted);
        assert!(response.media_id.is_none());
    }
}
