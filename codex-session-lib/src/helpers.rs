//! Small helpers shared by `io_task` and `handler`.

/// Format a `codex_codes::RequestId` as a String.
pub(crate) fn format_request_id(id: &codex_codes::RequestId) -> String {
    match id {
        codex_codes::RequestId::Integer(n) => n.to_string(),
        codex_codes::RequestId::String(s) => s.clone(),
    }
}

/// Count starts of visible tool work, not later sub-agent status updates.
pub(crate) fn item_counts_as_tool(item: &codex_codes::ThreadItemPayload) -> bool {
    use codex_codes::{SubAgentActivityKind, ThreadItemPayload as Item};
    matches!(
        item,
        Item::CommandExecution { .. }
            | Item::FileChange { .. }
            | Item::McpToolCall { .. }
            | Item::DynamicToolCall { .. }
            | Item::WebSearch { .. }
            | Item::ImageGeneration { .. }
            | Item::ImageView { .. }
            | Item::CollabAgentToolCall { .. }
            | Item::SubAgentActivity {
                kind: SubAgentActivityKind::Started,
                ..
            }
            | Item::Sleep { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_codes::RequestId;

    #[test]
    fn new_tool_work_counts_but_subagent_status_updates_do_not() {
        for wire in [
            r#"{"type":"webSearch","id":"x","query":"query"}"#,
            r#"{"type":"imageGeneration","id":"x","result":"","status":"inProgress"}"#,
            r#"{"type":"subAgentActivity","id":"x","agentPath":"/worker","agentThreadId":"t","kind":"started"}"#,
            r#"{"type":"dynamicToolCall","id":"x","tool":"lookup","arguments":{},"status":"inProgress"}"#,
        ] {
            let item: codex_codes::ThreadItemPayload = serde_json::from_str(wire).unwrap();
            assert!(item_counts_as_tool(&item), "{wire}");
        }
        for kind in ["interacted", "interrupted", "completed"] {
            let wire = format!(
                r#"{{"type":"subAgentActivity","id":"x","agentPath":"/worker","agentThreadId":"t","kind":"{kind}"}}"#
            );
            let item: codex_codes::ThreadItemPayload = serde_json::from_str(&wire).unwrap();
            assert!(!item_counts_as_tool(&item), "{wire}");
        }
    }

    #[test]
    fn request_id_display_handles_integers_and_strings() {
        assert_eq!(format_request_id(&RequestId::Integer(42)), "42");
        assert_eq!(format_request_id(&RequestId::String("abc".into())), "abc");
    }
}
