//! Replaceable, live-only text for a provider item. The completed item remains
//! the authoritative transcript record.
use serde::{Deserialize, Serialize};

pub const LIVE_PREVIEW_TYPE: &str = "agent_live_preview";
pub const LIVE_PREVIEW_BYTES: usize = 8 * 1024;
pub const LIVE_PREVIEW_ITEMS: usize = 12;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LivePreviewKind {
    CodexReply,
    CodexPlan,
    CodexReasoningSummary,
    CodexCommandOutput,
    CodexFileOutput,
    AntigravityReply,
    MuseReply,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct LivePreviewKey {
    /// Codex turn ID, Antigravity trajectory ID or Muse causation ID.
    pub turn: String,
    /// Codex item ID, Antigravity step index or Muse run stream ID.
    pub item: String,
    pub kind: LivePreviewKind,
    /// Codex summary index or Antigravity step index.
    pub part: i64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LivePreview {
    pub key: LivePreviewKey,
    pub text: String,
}

#[derive(Serialize)]
struct LivePreviewEnvelope {
    #[serde(rename = "type")]
    frame_type: &'static str,
    preview: LivePreview,
}

impl LivePreview {
    pub fn into_payload(self) -> serde_json::Value {
        serde_json::to_value(LivePreviewEnvelope {
            frame_type: LIVE_PREVIEW_TYPE,
            preview: self,
        })
        .unwrap_or_default()
    }

    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        if payload["type"] != LIVE_PREVIEW_TYPE {
            return None;
        }
        let preview: Self = serde_json::from_value(payload.get("preview")?.clone()).ok()?;
        (preview.text.len() <= LIVE_PREVIEW_BYTES
            && !preview.key.turn.is_empty()
            && preview.key.turn.len() <= 512
            && !preview.key.item.is_empty()
            && preview.key.item.len() <= 512)
            .then_some(preview)
    }
}
