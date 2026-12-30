use super::item_metadata::CodexItemMetadata;
use super::{
    app_view::ThreadItemPayload as AppServerThreadItem,
    exec_view::{FileUpdateChange, ThreadItem},
};
use serde::{Deserialize, Serialize};

// Local outer-`CodexEvent` enum is the project-specific wire shape: a hybrid
// of the codex exec JSONL format (`thread.started`, `item.started`, …) and
// the app-server JSON-RPC notifications (`turn/diff/updated`,
// `item/fileChange/patchUpdated`, …) projected into a single `tag = "type"`
// enum by the proxy. There is no upstream equivalent that covers both wire
// formats in one enum, so we keep this layer local.
//
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CodexEvent {
    #[serde(rename = "thread.started")]
    ThreadStarted { thread_id: Option<String> },
    #[serde(rename = "turn.started")]
    TurnStarted {},
    #[serde(rename = "turn.completed")]
    TurnCompleted {
        usage: Option<CodexUsage>,
        #[serde(default, rename = "duration_ms", alias = "durationMs")]
        duration_ms: Option<u64>,
        #[serde(default, rename = "turn_id", alias = "turnId")]
        turn_id: Option<String>,
        #[serde(default)]
        status: Option<String>,
    },
    #[serde(rename = "turn.failed")]
    TurnFailed { error: Option<CodexError> },
    #[serde(rename = "hook/completed")]
    HookCompleted {
        params: Box<crate::components::renderers::codex::app_view::HookCompletedNotification>,
    },
    #[serde(rename = "item.started")]
    ItemStarted { item: Option<CodexItem> },
    #[serde(rename = "item.updated")]
    ItemUpdated { item: Option<CodexItem> },
    #[serde(rename = "item.completed")]
    ItemCompleted { item: Option<CodexItem> },
    Error {
        #[serde(flatten)]
        error: shared::codex_errors::CodexErrorDetails,
    },
    // Streaming-delta / plan / diff notifications. The proxy forwards these as
    // `{"type": "<slash-named method>", "params": <inner-payload>}`. The
    // payload struct field names mirror codex-codes' generated types verbatim
    // (camelCase via the outer `rename_all = "snake_case"` would not match —
    // we provide aliases below for the camelCase wire format).
    #[serde(rename = "turn/diff/updated")]
    TurnDiffUpdated {
        params: Option<TurnDiffUpdatedParams>,
    },
    #[serde(rename = "item/fileChange/patchUpdated")]
    FileChangePatchUpdated {
        params: Option<FileChangePatchUpdatedParams>,
    },
    #[serde(rename = "turn/plan/updated")]
    TurnPlanUpdated {
        params: Option<TurnPlanUpdatedParams>,
    },
    #[serde(rename = "item/plan/delta")]
    PlanDelta { params: Option<PlanDeltaParams> },
    #[serde(rename = "item/reasoning/summaryPartAdded")]
    ReasoningSummaryPartAdded { params: Option<serde_json::Value> },
    #[serde(rename = "item/reasoning/textDelta")]
    ReasoningTextDelta { params: Option<serde_json::Value> },
    #[serde(rename = "thread/compacted")]
    ThreadCompacted {
        params: Option<ContextCompactedParams>,
    },
    #[serde(other)]
    Unknown,
}

impl CodexEvent {
    /// Let the normal raw transcript inspector display unrecognized payloads.
    pub fn has_known_view(&self) -> bool {
        !matches!(
            self,
            Self::Unknown
                | Self::ItemStarted {
                    item: Some(CodexItem::Other(_))
                }
                | Self::ItemUpdated {
                    item: Some(CodexItem::Other(_))
                }
                | Self::ItemCompleted {
                    item: Some(CodexItem::Other(_))
                }
        )
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CodexItem {
    /// Exec-level item wrapper used by the stable codex renderer paths.
    Thread(ThreadItem),
    Other(serde_json::Value),
    /// Exec-compatible display payload with app-server timing/phase preserved.
    ThreadWithMetadata {
        #[serde(flatten)]
        item: ThreadItem,
        #[serde(flatten)]
        metadata: CodexItemMetadata,
    },
    /// App-server item wrapper for item variants that the exec-level helper
    /// model intentionally does not expose yet, such as `contextCompaction`,
    /// `collabAgentToolCall`, and reasoning carried as `summary`/`content`.
    AppServer(Box<CodexAppServerItem>),
}

/// Portal extensions accompany the SDK item without changing provider file IDs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexAppServerItem {
    #[serde(flatten)]
    pub item: crate::components::renderers::codex::app_view::ThreadItem,
    #[serde(
        default,
        rename = "portalMedia",
        skip_serializing_if = "Option::is_none"
    )]
    pub portal_media: Option<shared::codex_media::CodexImageMedia>,
}

impl std::ops::Deref for CodexAppServerItem {
    type Target = crate::components::renderers::codex::app_view::ThreadItem;
    fn deref(&self) -> &Self::Target {
        &self.item
    }
}

impl<'de> Deserialize<'de> for CodexItem {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        // Parse metadata before normalizing the payload, including older
        // exec-compatible records that lack newer app-server required fields.
        let Ok(metadata) = CodexItemMetadata::deserialize(&value) else {
            return Ok(Self::Other(value));
        };
        // App-server reasoning puts its trace in `summary`/`content`. The
        // exec-level item only has `text`, so trying it first would parse
        // successfully and silently throw the trace away.
        let app_server_reasoning = value.get("type").and_then(|t| t.as_str()) == Some("reasoning")
            && (value.get("summary").is_some() || value.get("content").is_some());
        if !app_server_reasoning {
            if let Ok(item) = serde_json::from_value::<ThreadItem>(value.clone()) {
                return Ok(if metadata.has_values() {
                    Self::ThreadWithMetadata { item, metadata }
                } else {
                    Self::Thread(item)
                });
            }
        }
        CodexAppServerItem::deserialize(&value)
            .map(|item| Self::AppServer(Box::new(item)))
            .or_else(|_| Ok(Self::Other(value)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TurnDiffUpdatedParams {
    #[serde(default)]
    pub diff: Option<String>,
    #[serde(default, rename = "threadId", alias = "thread_id")]
    pub thread_id: Option<String>,
    #[serde(default, rename = "turnId", alias = "turn_id")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FileChangePatchUpdatedParams {
    /// The Portal file-change view matches the
    /// `{"type": "update"}` object shape of `kind` on the wire — the local
    /// mirror's `Option<String>` for `kind` was the root cause of #827.
    #[serde(default)]
    pub changes: Option<Vec<FileUpdateChange>>,
    #[serde(default, rename = "itemId", alias = "item_id")]
    pub item_id: Option<String>,
    #[serde(default, rename = "threadId", alias = "thread_id")]
    pub thread_id: Option<String>,
    #[serde(default, rename = "turnId", alias = "turn_id")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TurnPlanUpdatedParams {
    #[serde(default)]
    pub explanation: Option<String>,
    #[serde(default)]
    pub plan: Option<Vec<TurnPlanStep>>,
    #[serde(default, rename = "threadId", alias = "thread_id")]
    pub thread_id: Option<String>,
    #[serde(default, rename = "turnId", alias = "turn_id")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TurnPlanStep {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub step: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlanDeltaParams {
    #[serde(default)]
    pub delta: Option<String>,
    #[serde(default, rename = "itemId", alias = "item_id")]
    pub item_id: Option<String>,
    #[serde(default, rename = "threadId", alias = "thread_id")]
    pub thread_id: Option<String>,
    #[serde(default, rename = "turnId", alias = "turn_id")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContextCompactedParams {
    #[serde(default, rename = "threadId", alias = "thread_id")]
    pub thread_id: Option<String>,
    #[serde(default, rename = "turnId", alias = "turn_id")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodexUsage {
    #[serde(default)]
    pub last: Option<CodexTokenUsage>,
    #[serde(default)]
    pub total: Option<CodexTokenUsage>,
    #[serde(default, rename = "model_context_window", alias = "modelContextWindow")]
    pub model_context_window: Option<u64>,
    // Legacy flat shape from older portal proxies.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodexTokenUsage {
    #[serde(default, rename = "inputTokens", alias = "input_tokens")]
    pub input_tokens: Option<u64>,
    #[serde(default, rename = "cachedInputTokens", alias = "cached_input_tokens")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, rename = "outputTokens", alias = "output_tokens")]
    pub output_tokens: Option<u64>,
    #[serde(
        default,
        rename = "reasoningOutputTokens",
        alias = "reasoning_output_tokens"
    )]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(default, rename = "totalTokens", alias = "total_tokens")]
    pub total_tokens: Option<u64>,
}

impl CodexUsage {
    pub(super) fn input_tokens(&self) -> u64 {
        self.last
            .as_ref()
            .and_then(|u| u.input_tokens)
            .or(self.input_tokens)
            .unwrap_or(0)
    }

    pub(super) fn cached_input_tokens(&self) -> u64 {
        self.last
            .as_ref()
            .and_then(|u| u.cached_input_tokens)
            .or(self.cached_input_tokens)
            .unwrap_or(0)
    }

    pub(super) fn output_tokens(&self) -> u64 {
        self.last
            .as_ref()
            .and_then(|u| u.output_tokens)
            .or(self.output_tokens)
            .unwrap_or(0)
    }

    pub(super) fn reasoning_output_tokens(&self) -> u64 {
        self.last
            .as_ref()
            .and_then(|u| u.reasoning_output_tokens)
            .unwrap_or(0)
    }

    pub(super) fn total_tokens(&self) -> u64 {
        self.last
            .as_ref()
            .and_then(|u| u.total_tokens)
            .unwrap_or_else(|| {
                self.input_tokens()
                    + self.cached_input_tokens()
                    + self.output_tokens()
                    + self.reasoning_output_tokens()
            })
    }

    pub(super) fn thread_total_tokens(&self) -> Option<u64> {
        self.total.as_ref().and_then(|usage| usage.total_tokens)
    }
}

pub type CodexError = shared::codex_errors::CodexErrorDetails;

/// Stable per-item identifier carried through the `started` → `updated` →
/// `completed` lifecycle. Used by the message-group dedup pass to collapse
/// progressive lifecycle events for the same item into a single rendered
/// card (#776 — bash commands were rendering twice as "running" +
/// "completed" cards).
///
/// Returns `&str` rather than wrapping the upstream `id: String` field
/// directly so the API mirrors the pre-typed-SDK `CodexItem::id()` method
/// for the existing call sites — no allocation, just a borrow.
pub fn thread_item_id(item: &ThreadItem) -> &str {
    match item {
        ThreadItem::UserMessage(it) => &it.id,
        ThreadItem::AgentMessage(it) => &it.id,
        ThreadItem::Reasoning(it) => &it.id,
        ThreadItem::CommandExecution(it) => &it.id,
        ThreadItem::FileChange(it) => &it.id,
        ThreadItem::McpToolCall(it) => &it.id,
        ThreadItem::WebSearch(it) => &it.id,
        ThreadItem::TodoList(it) => &it.id,
        ThreadItem::Error(it) => &it.id,
    }
}

pub fn codex_item_id(item: &CodexItem) -> Option<&str> {
    match item {
        CodexItem::Thread(it) | CodexItem::ThreadWithMetadata { item: it, .. } => {
            Some(thread_item_id(it))
        }
        CodexItem::Other(value) => value.get("id").and_then(serde_json::Value::as_str),
        CodexItem::AppServer(item) => match &item.payload {
            AppServerThreadItem::UserMessage { id, .. }
            | AppServerThreadItem::HookPrompt { id, .. }
            | AppServerThreadItem::AgentMessage { id, .. }
            | AppServerThreadItem::Plan { id, .. }
            | AppServerThreadItem::Reasoning { id, .. }
            | AppServerThreadItem::CommandExecution { id, .. }
            | AppServerThreadItem::FileChange { id, .. }
            | AppServerThreadItem::McpToolCall { id, .. }
            | AppServerThreadItem::DynamicToolCall { id, .. }
            | AppServerThreadItem::CollabAgentToolCall { id, .. }
            | AppServerThreadItem::SubAgentActivity { id, .. }
            | AppServerThreadItem::WebSearch { id, .. }
            | AppServerThreadItem::ImageView { id, .. }
            | AppServerThreadItem::Sleep { id, .. }
            | AppServerThreadItem::ImageGeneration { id, .. }
            | AppServerThreadItem::EnteredReviewMode { id, .. }
            | AppServerThreadItem::ExitedReviewMode { id, .. }
            | AppServerThreadItem::ContextCompaction { id, .. }
            | AppServerThreadItem::FunctionCallOutput { id, .. } => Some(id),
        },
    }
}

/// The `item_id` a Codex event carries, if any. Returns `None` for events
/// without items (turn-level events, deltas, errors). The group renderer uses this to dedupe progressive
/// `ItemStarted` / `ItemUpdated` / `ItemCompleted` events for the same item
/// into a single rendered card (#776).
pub fn codex_event_item_id(event: &CodexEvent) -> Option<String> {
    match event {
        CodexEvent::ItemStarted { item }
        | CodexEvent::ItemUpdated { item }
        | CodexEvent::ItemCompleted { item } => codex_item_id(item.as_ref()?).map(str::to_string),
        // Per-file patch updates (`item/fileChange/patchUpdated`) are cumulative
        // too — Codex re-sends the full file patch on every tick. Surfacing
        // their `item_id` here lets the group dedup keep only the final patch,
        // and collapses them against the matching `item.*{file_change}`
        // lifecycle events that carry the same id.
        CodexEvent::FileChangePatchUpdated { params } => {
            params.as_ref().and_then(|p| p.item_id.clone())
        }
        _ => None,
    }
}
