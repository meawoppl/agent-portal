use crate::default_continuation_reason;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
    #[serde(rename = "schedule_access_request")]
    ScheduleAccessRequest {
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
            Self::ScheduleAccessRequest { request_id } => f
                .debug_tuple("ScheduleAccessRequest")
                .field(request_id)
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
