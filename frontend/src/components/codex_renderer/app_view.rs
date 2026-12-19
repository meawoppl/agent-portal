//! App-server item fields consumed by transcript rendering. Opaque provider details stay JSON.
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadItem {
    #[serde(flatten)]
    pub payload: ThreadItemPayload,
    #[serde(
        rename = "startedAtMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub started_at_ms: Option<i64>,
    #[serde(
        rename = "completedAtMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub completed_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ThreadItemPayload {
    #[serde(rename = "userMessage")]
    UserMessage {
        #[serde(rename = "clientId", default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        content: Vec<Value>,
        id: String,
    },
    #[serde(rename = "hookPrompt")]
    HookPrompt {
        fragments: Vec<Value>,
        id: String,
    },
    #[serde(rename = "agentMessage")]
    AgentMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<Value>,
        #[serde(
            rename = "fileEnvironment",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        file_environment: Option<MessageFileEnvironment>,
        id: String,
        #[serde(
            rename = "memoryCitation",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        memory_citation: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moderation: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<MessagePhase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        questions: Option<Vec<Value>>,
        text: String,
    },
    Plan {
        id: String,
        text: String,
    },
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Vec<String>>,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<Vec<String>>,
    },
    #[serde(rename = "commandExecution")]
    CommandExecution {
        #[serde(
            rename = "aggregatedOutput",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        aggregated_output: Option<String>,
        command: String,
        #[serde(rename = "commandActions")]
        command_actions: Vec<Value>,
        cwd: Value,
        #[serde(
            rename = "durationMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        duration_ms: Option<i64>,
        #[serde(rename = "exitCode", default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        id: String,
        #[serde(rename = "pluginId", default, skip_serializing_if = "Option::is_none")]
        plugin_id: Option<String>,
        #[serde(rename = "processId", default, skip_serializing_if = "Option::is_none")]
        process_id: Option<String>,
        #[serde(
            rename = "scriptPath",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        script_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<Value>,
        status: Value,
    },
    #[serde(rename = "fileChange")]
    FileChange {
        changes: Vec<Value>,
        id: String,
        status: Value,
    },
    #[serde(rename = "mcpToolCall")]
    McpToolCall {
        #[serde(
            rename = "appContext",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        app_context: Option<Value>,
        arguments: Value,
        #[serde(
            rename = "durationMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        duration_ms: Option<i64>,
        #[serde(
            rename = "environmentId",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        environment_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
        id: String,
        #[serde(
            rename = "mcpAppResourceUri",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        mcp_app_resource_uri: Option<String>,
        #[serde(rename = "mcpAppUi", default, skip_serializing_if = "Option::is_none")]
        mcp_app_ui: Option<Value>,
        #[serde(rename = "pluginId", default, skip_serializing_if = "Option::is_none")]
        plugin_id: Option<String>,
        #[serde(
            rename = "readOnlyHint",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        read_only_hint: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        server: String,
        status: Value,
        tool: String,
    },
    #[serde(rename = "dynamicToolCall")]
    DynamicToolCall {
        arguments: Value,
        #[serde(
            rename = "contentItems",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        content_items: Option<Vec<DynamicToolCallOutputContentItem>>,
        #[serde(
            rename = "durationMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        duration_ms: Option<i64>,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        status: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        success: Option<bool>,
        tool: String,
    },
    #[serde(rename = "collabAgentToolCall")]
    CollabAgentToolCall {
        #[serde(rename = "agentsStates")]
        agents_states: std::collections::BTreeMap<String, CollabAgentState>,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(
            rename = "reasoningEffort",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        reasoning_effort: Option<ReasoningEffort>,
        #[serde(rename = "receiverThreadIds")]
        receiver_thread_ids: Vec<String>,
        #[serde(rename = "senderThreadId")]
        sender_thread_id: String,
        status: Value,
        tool: Value,
    },
    #[serde(rename = "subAgentActivity")]
    SubAgentActivity {
        #[serde(rename = "agentPath")]
        agent_path: String,
        #[serde(rename = "agentThreadId")]
        agent_thread_id: String,
        id: String,
        kind: SubAgentActivityKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(
            rename = "reasoningEffort",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        reasoning_effort: Option<ReasoningEffort>,
    },
    #[serde(rename = "webSearch")]
    WebSearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<Value>,
        id: String,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        results: Option<Vec<Value>>,
    },
    #[serde(rename = "imageView")]
    ImageView {
        id: String,
        path: LegacyAppPathString,
        #[serde(rename = "pathUri", default, skip_serializing_if = "Option::is_none")]
        path_uri: Option<Value>,
    },
    Sleep {
        #[serde(rename = "durationMs")]
        duration_ms: i64,
        id: String,
    },
    #[serde(rename = "imageGeneration")]
    ImageGeneration {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<Value>,
        #[serde(
            rename = "generationId",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        generation_id: Option<String>,
        id: String,
        #[serde(flatten)]
        image: GeneratedImageRef,
        #[serde(
            rename = "imageMetadata",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        image_metadata: Option<serde_json::Map<String, Value>>,
        #[serde(
            rename = "inputImages",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        input_images: Option<Vec<Value>>,
        #[serde(
            rename = "revisedPrompt",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        revised_prompt: Option<String>,
        #[serde(rename = "savedPath", default, skip_serializing_if = "Option::is_none")]
        saved_path: Option<AbsolutePathBuf>,
        #[serde(
            rename = "savedPathDisplay",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        saved_path_display: Option<String>,
        #[serde(
            rename = "savedPathUri",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        saved_path_uri: Option<Value>,
        status: String,
        #[serde(
            rename = "transparentBackground",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        transparent_background: Option<bool>,
    },
    #[serde(rename = "enteredReviewMode")]
    EnteredReviewMode {
        id: String,
        review: String,
    },
    #[serde(rename = "exitedReviewMode")]
    ExitedReviewMode {
        id: String,
        review: String,
    },
    #[serde(rename = "contextCompaction")]
    ContextCompaction {
        id: String,
    },
    #[serde(rename = "functionCallOutput")]
    FunctionCallOutput {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        output: FunctionCallOutputBody,
        #[serde(
            rename = "isSteer",
            default,
            skip_serializing_if = "std::ops::Not::not"
        )]
        is_steer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<FunctionCallOutputKind>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum MessagePhase {
    #[serde(rename = "commentary")]
    Commentary,
    #[serde(rename = "partial_answer")]
    PartialAnswer,
    #[serde(rename = "final_answer")]
    FinalAnswer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabAgentState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub status: CollabAgentStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum CollabAgentStatus {
    #[serde(rename = "pendingInit")]
    PendingInit,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "interrupted")]
    Interrupted,
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "errored")]
    Errored,
    #[serde(rename = "shutdown")]
    Shutdown,
    #[serde(rename = "notFound")]
    NotFound,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct ReasoningEffort(pub String);

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct LegacyAppPathString(pub String);

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct AbsolutePathBuf(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GeneratedImageRef {
    File {
        #[serde(rename = "fileId")]
        file_id: String,
    },
    Inline {
        result: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubAgentActivityKind {
    #[serde(rename = "started")]
    Started,
    #[serde(rename = "interacted")]
    Interacted,
    #[serde(rename = "interrupted")]
    Interrupted,
    #[serde(rename = "completed")]
    Completed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DynamicToolCallOutputContentItem {
    #[serde(rename = "inputText")]
    InputText { text: String },
    #[serde(rename = "inputImage")]
    InputImage {
        #[serde(rename = "imageUrl")]
        image_url: String,
    },
    #[serde(rename = "inputAudio")]
    InputAudio {
        #[serde(rename = "audioUrl")]
        audio_url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FunctionCallOutputBody {
    Text(String),
    Items(Vec<Value>),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FunctionCallOutputKind {
    #[serde(rename = "toolResult")]
    ToolResult,
    #[serde(rename = "delegation")]
    Delegation,
    #[serde(rename = "automation")]
    Automation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookCompletedNotification {
    pub run: HookRunSummary,
    #[serde(rename = "threadId", default)]
    pub thread_id: String,
    #[serde(rename = "turnId", default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookRunSummary {
    #[serde(
        rename = "completedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub completed_at: Option<i64>,
    #[serde(rename = "displayOrder", default)]
    pub display_order: i64,
    #[serde(
        rename = "durationMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub entries: Vec<HookOutputEntry>,
    #[serde(rename = "eventName")]
    pub event_name: HookEventName,
    #[serde(rename = "executionMode")]
    pub execution_mode: Value,
    #[serde(rename = "handlerType")]
    pub handler_type: Value,
    #[serde(default)]
    pub id: String,
    pub scope: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
    #[serde(rename = "sourcePath")]
    pub source_path: LegacyAppPathString,
    #[serde(rename = "startedAt", default)]
    pub started_at: i64,
    pub status: HookRunStatus,
    #[serde(
        rename = "statusMessage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub status_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum HookRunStatus {
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "blocked")]
    Blocked,
    #[serde(rename = "stopped")]
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum HookEventName {
    #[serde(rename = "preModelRequest")]
    PreModelRequest,
    #[serde(rename = "postModelRequest")]
    PostModelRequest,
    #[serde(rename = "preToolUse")]
    PreToolUse,
    #[serde(rename = "permissionRequest")]
    PermissionRequest,
    #[serde(rename = "postToolUse")]
    PostToolUse,
    #[serde(rename = "preCompact")]
    PreCompact,
    #[serde(rename = "postCompact")]
    PostCompact,
    #[serde(rename = "sessionStart")]
    SessionStart,
    #[serde(rename = "sessionEnd")]
    SessionEnd,
    #[serde(rename = "userPromptSubmit")]
    UserPromptSubmit,
    #[serde(rename = "subagentStart")]
    SubagentStart,
    #[serde(rename = "subagentStop")]
    SubagentStop,
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "interrupt")]
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookOutputEntry {
    pub kind: HookOutputEntryKind,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum HookOutputEntryKind {
    #[serde(rename = "warning")]
    Warning,
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "feedback")]
    Feedback,
    #[serde(rename = "context")]
    Context,
    #[serde(rename = "error")]
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageFileEnvironment {
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<LegacyAppPathString>,
    pub workspace_roots: Vec<LegacyAppPathString>,
}
