use codex_codes::{GeneratedImageRef, ThreadItemPayload};
use serde::{Deserialize, Serialize};
use shared::codex_media::CodexImageMedia;
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
enum EventKind {
    #[serde(rename = "item.started")]
    Started,
    #[serde(rename = "item.updated")]
    Updated,
    #[serde(rename = "item.completed")]
    Completed,
}

#[derive(Deserialize, Serialize)]
struct ItemEvent {
    #[serde(rename = "type")]
    kind: EventKind,
    item: codex_codes::protocol::ThreadItem,
}
#[derive(Serialize)]
struct NormalizedEvent {
    #[serde(rename = "type")]
    kind: EventKind,
    item: NormalizedItem,
}
#[derive(Serialize)]
struct NormalizedItem {
    #[serde(flatten)]
    item: codex_codes::protocol::ThreadItem,
    #[serde(rename = "portalMedia")]
    media: CodexImageMedia,
}

pub(crate) struct ImportedImage {
    event: ItemEvent,
    pub inline: String,
    pub native_reference: bool,
}
impl ImportedImage {
    pub fn decode(content: &serde_json::Value) -> Option<Self> {
        let mut event = ItemEvent::deserialize(content).ok()?;
        let ThreadItemPayload::ImageGeneration {
            image, saved_path, ..
        } = &mut event.item.payload
        else {
            return None;
        };
        let native_reference =
            saved_path.is_some() || matches!(image, GeneratedImageRef::File { .. });
        let inline = match image {
            GeneratedImageRef::Inline { result } => std::mem::take(result),
            GeneratedImageRef::File { .. } => String::new(),
        };
        Some(Self {
            event,
            inline,
            native_reference,
        })
    }
    pub fn started(&self) -> bool {
        matches!(self.event.kind, EventKind::Started)
    }
    pub fn with_media(self, media: CodexImageMedia) -> serde_json::Result<serde_json::Value> {
        serde_json::to_value(NormalizedEvent {
            kind: self.event.kind,
            item: NormalizedItem {
                item: self.event.item,
                media,
            },
        })
    }
}
