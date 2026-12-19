//! Frontend entry to native Claude frame decoding for live assembly, diagnostics,
//! and task lifecycle tracking. Display projections live in message_renderer.

pub(crate) use claude_codes::io::{
    AnthropicError, ApiErrorParams, AssistantUsage, CommandLifecycleMessage, CommandLifecycleState,
    ContentBlock, ContentDelta, ConversationResetMessage, ImageSource, ImageSourceType,
    KnownSystemEvent, LiveContent, LiveMessage, MediaType, PermissionDecisionReasonType,
    RateLimitEvent, ResultMessage, StreamAssembler, StreamEvent, SystemMessage, SystemSubtype,
    TaskNotificationMessage, TaskStartedMessage, TaskStatus, TaskType, ToolResultMeta,
    UnifiedWindowUsage, UsageScopeUsage,
};
pub(crate) use claude_codes::tool_inputs::ToolInput;
#[cfg(test)]
pub(crate) use claude_codes::HandbackReport;
pub(crate) use claude_codes::{
    ClaudeOutput, CommandWakeupSource, FastModeDisabledReason, PermissionCheckStatus,
    PermissionCheckStatusMessage, PermissionDecisionOutcome, PromptSubmitOutcomeKind,
    RateLimitScope, TaskHandback, ToolPermissionDecision,
};

pub(crate) fn parse_output(wire: &str) -> serde_json::Result<ClaudeOutput> {
    serde_json::from_str(wire)
}

pub(crate) fn decode_output(value: serde_json::Value) -> serde_json::Result<ClaudeOutput> {
    serde_json::from_value(value)
}
