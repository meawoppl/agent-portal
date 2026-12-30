//! Live tool-progress strip and permission-check status.

use crate::utils::non_empty;

// --- Ephemeral tool-progress ("active tool" strip) ------------------------
//
// Live heartbeats for long-running tools arrive on the non-persisted
// `WsEvent::ToolProgress` side-channel (see `websocket.rs`) roughly every 30s.
// The view holds an ordered list of currently-running tools and renders a
// trailing status strip ("Bash running — 1m 30s"). We deliberately keep this
// OUT of the memoized message-render pipeline: folding a per-heartbeat-changing
// map into `MessageRenderer` props would re-render the whole transcript every
// 30s. A trailing strip re-renders only itself — the framework's grain.

/// One currently-running tool tracked for the live "active tool" strip.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActiveToolProgress {
    /// Correlation key = the running tool's id (see [`running_tool_key`]).
    pub key: String,
    pub tool_name: String,
    pub elapsed_seconds: f64,
    /// The `Task` sub-agent behind this tool, when Claude reports one (#1474).
    /// Renders as a qualifier on the pill so a long `Task` says *which* agent
    /// is running.
    pub subagent_type: Option<String>,
    /// Retry state while the sub-agent is retrying after an error (#1474).
    /// Present only mid-retry, so a flaky sub-agent turn is legible instead of
    /// looking like an unexplained stall.
    pub subagent_retry: Option<shared::SubagentRetryStatus>,
}

/// Derive the correlation key for a heartbeat: the *running* tool's id.
///
/// Claude's `tool_progress` frame carries `tool_use_id` = `<base>-heartbeat-N`
/// and, in production, `parent_tool_use_id` = the base tool id. The base id is
/// what the eventual `tool_result` block carries, so keying on it lets us clear
/// the entry when the tool finishes. Prefer `parent_tool_use_id`; otherwise
/// strip the `-heartbeat-N` suffix from `tool_use_id` (older/edge wire shapes
/// where the parent is absent); fall back to `tool_use_id` verbatim.
pub(crate) fn running_tool_key(tool_use_id: &str, parent_tool_use_id: Option<&str>) -> String {
    if let Some(parent) = parent_tool_use_id.filter(|p| shared::strings::is_non_empty(p)) {
        return parent.to_string();
    }
    match tool_use_id.rsplit_once("-heartbeat-") {
        Some((base, _)) if !base.is_empty() => base.to_string(),
        _ => tool_use_id.to_string(),
    }
}

/// Upsert a heartbeat into the ordered active-tool list: refresh an existing
/// entry in place (preserving display order) or append a new one.
/// Order-preserving so the strip doesn't reshuffle every 30s.
///
/// The two sub-agent fields (#1474) merge differently, on purpose:
///
/// - `subagent_type` is **sticky**. It identifies *which* `Task` agent is
///   running, which cannot change for a given tool id, so a later frame that
///   omits it keeps the known label rather than flickering it away.
/// - `subagent_retry` is **replaced every frame**, including with `None`.
///   It is transient state, and its absence is meaningful: it means the
///   sub-agent is no longer retrying, so the badge must clear.
pub(crate) fn upsert_tool_progress(
    list: &mut Vec<ActiveToolProgress>,
    incoming: ActiveToolProgress,
) {
    if let Some(existing) = list.iter_mut().find(|t| t.key == incoming.key) {
        existing.tool_name = incoming.tool_name;
        existing.elapsed_seconds = incoming.elapsed_seconds;
        if incoming.subagent_type.is_some() {
            existing.subagent_type = incoming.subagent_type;
        }
        existing.subagent_retry = incoming.subagent_retry;
    } else {
        list.push(incoming);
    }
}

/// Prune finished tools from the active-tool list given a freshly-arrived
/// output message. A turn terminator (`result`) means nothing is running, so
/// the whole list clears; otherwise any tool whose id appears as a
/// `tool_result` in the message is done and its entry is dropped. Returns
/// whether anything changed (so the caller can skip a re-render).
pub(crate) fn clear_completed_tools(list: &mut Vec<ActiveToolProgress>, content: &str) -> bool {
    if list.is_empty() {
        return false;
    }
    let Ok(output) = crate::claude_adapter::parse_output(content) else {
        return false;
    };
    match output {
        // Turn over → nothing is running anymore.
        crate::claude_adapter::ClaudeOutput::Result(_) => {
            list.clear();
            true
        }
        crate::claude_adapter::ClaudeOutput::User(user) => {
            let finished = tool_result_ids(&user.message.content);
            prune_keys(list, &finished)
        }
        crate::claude_adapter::ClaudeOutput::Assistant(asst) => {
            let finished = tool_result_ids(&asst.message.content);
            prune_keys(list, &finished)
        }
        _ => false,
    }
}

fn tool_result_ids(blocks: &[crate::claude_adapter::ContentBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|b| match b {
            crate::claude_adapter::ContentBlock::ToolResult(tr) => Some(tr.tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

fn prune_keys(list: &mut Vec<ActiveToolProgress>, finished: &[String]) -> bool {
    if finished.is_empty() {
        return false;
    }
    let before = list.len();
    list.retain(|t| !finished.contains(&t.key));
    list.len() != before
}

/// Format an elapsed-seconds count as a compact human duration: `45s`,
/// `1m 30s`, `1h 05m` (seconds dropped past an hour to stay short).
pub(crate) fn format_tool_elapsed(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Display-only checks, keyed by tool plus subagent identity. They never
/// enter transcript state; a best-effort signal must not decide permission.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PermissionCheck {
    pub tool_use_id: String,
    pub agent_id: Option<String>,
}

pub(crate) fn update_permission_checks(
    checks: &mut Vec<PermissionCheck>,
    status: &crate::claude_adapter::PermissionCheckStatusMessage,
) {
    let key = PermissionCheck {
        tool_use_id: status.tool_use_id.clone(),
        agent_id: status.agent_id.clone(),
    };
    checks.retain(|check| check != &key);
    if status.status == crate::claude_adapter::PermissionCheckStatus::Checking {
        // Live best-effort state is bounded even if a CLI loses its done frame.
        if checks.len() >= 128 {
            checks.remove(0);
        }
        checks.push(key);
    }
}

pub(crate) fn clear_permission_checks(checks: &mut Vec<PermissionCheck>, content: &str) {
    if checks.is_empty() {
        return;
    }
    let Ok(output) = crate::claude_adapter::parse_output(content) else {
        return;
    };
    let (ids, agent_id) = match output {
        crate::claude_adapter::ClaudeOutput::Result(_) => {
            checks.clear();
            return;
        }
        crate::claude_adapter::ClaudeOutput::Assistant(asst) => {
            (tool_frame_ids(&asst.message.content), asst.agent_id)
        }
        crate::claude_adapter::ClaudeOutput::User(user) => {
            (tool_frame_ids(&user.message.content), user.agent_id)
        }
        crate::claude_adapter::ClaudeOutput::ToolProgress(tool) => (
            vec![running_tool_key(
                &tool.tool_use_id,
                tool.parent_tool_use_id.as_deref(),
            )],
            None,
        ),
        crate::claude_adapter::ClaudeOutput::System(system) => {
            if let Some(crate::claude_adapter::KnownSystemEvent::PermissionDenied(denied)) =
                system.as_known_system_event()
            {
                (vec![denied.tool_use_id], denied.agent_id)
            } else {
                return;
            }
        }
        _ => return,
    };
    checks.retain(|check| check.agent_id != agent_id || !ids.contains(&check.tool_use_id));
}

fn tool_frame_ids(blocks: &[crate::claude_adapter::ContentBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|block| match block {
            crate::claude_adapter::ContentBlock::ToolUse(tool) => Some(tool.id.clone()),
            crate::claude_adapter::ContentBlock::ToolResult(tool) => Some(tool.tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

/// Derive a one-line human summary from a neutral ephemeral live-status frame
/// (`WsEvent::Ephemeral`) for the transient status strip.
///
/// The payload is opaque wire JSON by design — the frontend can't depend on
/// the native `muse-codes` types — so this reads it defensively: streaming
/// text (`payload.text`) or a status message (`payload.event.message`) when
/// present, else the dotted `payload_type` as a fallback label so an unmodeled
/// frame still names itself instead of showing nothing. Returns `None` only
/// when the frame carries no usable signal at all.
///
/// Muse records bypass this summary and replay into their task tree; this is
/// the conservative fallback for other ephemeral producers.
pub(crate) fn ephemeral_summary(payload: &serde_json::Value) -> Option<String> {
    let inner = payload.get("payload");
    // Streaming output text (muse `run.output.delta`).
    if let Some(text) = non_empty(inner.and_then(|p| p.get("text")).and_then(|t| t.as_str())) {
        return Some(text.to_string());
    }
    // Status message (muse `task.lifecycle.status`).
    if let Some(msg) = non_empty(
        inner
            .and_then(|p| p.get("event"))
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str()),
    ) {
        return Some(msg.to_string());
    }
    // Fallback: name the frame by its type rather than showing nothing.
    non_empty(payload.get("payload_type").and_then(|t| t.as_str())).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn permission_checks_are_keyed_and_cleared_by_completion() {
        let frame = |status, agent: Option<&str>| {
            serde_json::from_value::<crate::claude_adapter::PermissionCheckStatusMessage>(serde_json::json!({"tool_use_id":"tool","agent_id":agent,"status":status,"uuid":"f","session_id":"s"})).unwrap()
        };
        let mut checks = vec![];
        update_permission_checks(&mut checks, &frame("checking", None));
        update_permission_checks(&mut checks, &frame("checking", Some("sub")));
        update_permission_checks(&mut checks, &frame("checking", None));
        assert_eq!(checks.len(), 2);
        update_permission_checks(&mut checks, &frame("done", Some("sub")));
        assert_eq!(checks.len(), 1);
        clear_permission_checks(
            &mut checks,
            r#"{"type":"user","session_id":"00000000-0000-0000-0000-000000000000","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool","content":"ok"}]}}"#,
        );
        assert!(checks.is_empty());
        update_permission_checks(&mut checks, &frame("checking", None));
        clear_permission_checks(
            &mut checks,
            r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":0,"duration_api_ms":0,"num_turns":1,"total_cost_usd":0,"session_id":"s"}"#,
        );
        assert!(checks.is_empty());
    }

    #[test]
    fn ephemeral_summary_prefers_streaming_text() {
        let frame = json!({
            "payload_type": "run.output.delta",
            "payload": {"text": "  hello world  "}
        });
        assert_eq!(ephemeral_summary(&frame).as_deref(), Some("hello world"));
    }

    #[test]
    fn ephemeral_summary_falls_back_to_status_message() {
        let frame = json!({
            "payload_type": "task.lifecycle.status",
            "payload": {"event": {"message": "opening stream"}}
        });
        assert_eq!(ephemeral_summary(&frame).as_deref(), Some("opening stream"));
    }

    #[test]
    fn ephemeral_summary_labels_unmodeled_frames_by_type() {
        // No text/message — an unmodeled ephemeral still names itself.
        let frame = json!({"payload_type": "subagent.progress.heartbeat", "payload": {}});
        assert_eq!(
            ephemeral_summary(&frame).as_deref(),
            Some("subagent.progress.heartbeat")
        );
    }

    #[test]
    fn ephemeral_summary_none_when_no_signal() {
        assert_eq!(ephemeral_summary(&json!({"payload": {}})), None);
    }

    // --- tool-progress ("active tool" strip) ---

    #[test]
    fn running_tool_key_prefers_parent_then_strips_heartbeat_suffix() {
        // Production shape: parent is the base tool id → key on it.
        assert_eq!(
            running_tool_key("toolu_01abc-heartbeat-3", Some("toolu_01abc")),
            "toolu_01abc"
        );
        // No parent → strip the -heartbeat-N suffix from tool_use_id.
        assert_eq!(
            running_tool_key("toolu_01abc-heartbeat-0", None),
            "toolu_01abc"
        );
        // Empty parent is treated as absent.
        assert_eq!(
            running_tool_key("toolu_01abc-heartbeat-0", Some("")),
            "toolu_01abc"
        );
        // No suffix and no parent → verbatim.
        assert_eq!(running_tool_key("toolu_01abc", None), "toolu_01abc");
    }

    /// A plain tool heartbeat (no sub-agent fields) — the common case.
    fn progress(key: &str, tool_name: &str, elapsed_seconds: f64) -> ActiveToolProgress {
        ActiveToolProgress {
            key: key.into(),
            tool_name: tool_name.into(),
            elapsed_seconds,
            subagent_type: None,
            subagent_retry: None,
        }
    }

    fn retry(attempt: u64, max_retries: u64) -> shared::SubagentRetryStatus {
        shared::SubagentRetryStatus {
            attempt,
            max_retries,
            error_category: "overloaded".into(),
        }
    }

    #[test]
    fn upsert_tool_progress_refreshes_in_place_preserving_order() {
        let mut list = Vec::new();
        upsert_tool_progress(&mut list, progress("a", "Bash", 30.0));
        upsert_tool_progress(&mut list, progress("b", "Read", 30.0));
        // Refresh "a": elapsed updates, order stays [a, b].
        upsert_tool_progress(&mut list, progress("a", "Bash", 60.0));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].key, "a");
        assert_eq!(list[0].elapsed_seconds, 60.0);
        assert_eq!(list[1].key, "b");
    }

    #[test]
    fn upsert_keeps_known_subagent_type_when_a_later_frame_omits_it() {
        // `subagent_type` identifies which Task agent is running and cannot
        // change for a tool id, so a frame without it must not blank the label.
        let mut list = Vec::new();
        let mut first = progress("a", "Task", 30.0);
        first.subagent_type = Some("code-reviewer".into());
        upsert_tool_progress(&mut list, first);
        upsert_tool_progress(&mut list, progress("a", "Task", 60.0));
        assert_eq!(list[0].subagent_type.as_deref(), Some("code-reviewer"));
        assert_eq!(list[0].elapsed_seconds, 60.0);
    }

    #[test]
    fn upsert_clears_retry_when_the_next_frame_is_not_retrying() {
        // Retry state is transient: its ABSENCE means the sub-agent stopped
        // retrying, so the badge has to clear or it would stick forever.
        let mut list = Vec::new();
        let mut retrying = progress("a", "Task", 30.0);
        retrying.subagent_retry = Some(retry(2, 3));
        upsert_tool_progress(&mut list, retrying);
        assert!(list[0].subagent_retry.is_some());

        upsert_tool_progress(&mut list, progress("a", "Task", 60.0));
        assert!(
            list[0].subagent_retry.is_none(),
            "a non-retrying frame must clear the retry badge"
        );
    }

    #[test]
    fn upsert_advances_the_retry_attempt() {
        let mut list = Vec::new();
        let mut first = progress("a", "Task", 30.0);
        first.subagent_retry = Some(retry(1, 3));
        upsert_tool_progress(&mut list, first);
        let mut second = progress("a", "Task", 60.0);
        second.subagent_retry = Some(retry(2, 3));
        upsert_tool_progress(&mut list, second);
        assert_eq!(list[0].subagent_retry.as_ref().unwrap().attempt, 2);
    }

    #[test]
    fn clear_completed_tools_drops_matching_tool_result() {
        let mut list = vec![
            progress("toolu_01", "Bash", 90.0),
            progress("toolu_02", "Read", 30.0),
        ];
        let user_result = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_01",
                    "content": "done",
                }]
            },
            "session_id": "01890000-0000-7000-8000-000000000001",
        })
        .to_string();
        assert!(clear_completed_tools(&mut list, &user_result));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key, "toolu_02");
    }

    #[test]
    fn clear_completed_tools_clears_all_on_turn_result() {
        let mut list = vec![progress("toolu_01", "Bash", 90.0)];
        let result = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 100,
            "duration_api_ms": 80,
            "num_turns": 1,
            "session_id": "01890000-0000-7000-8000-000000000001",
            "total_cost_usd": 0.0,
        })
        .to_string();
        assert!(clear_completed_tools(&mut list, &result));
        assert!(list.is_empty());
    }

    #[test]
    fn clear_completed_tools_is_noop_for_unrelated_message() {
        let mut list = vec![progress("toolu_01", "Bash", 90.0)];
        let assistant = serde_json::json!({
            "type": "assistant",
            "message": {
                "id": "msg_1",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [{"type": "text", "text": "still working"}],
            },
            "session_id": "01890000-0000-7000-8000-000000000001",
        })
        .to_string();
        assert!(!clear_completed_tools(&mut list, &assistant));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn format_tool_elapsed_shapes() {
        assert_eq!(format_tool_elapsed(0.0), "0s");
        assert_eq!(format_tool_elapsed(45.0), "45s");
        assert_eq!(format_tool_elapsed(90.0), "1m 30s");
        assert_eq!(format_tool_elapsed(3725.0), "1h 02m");
        // Negative guards to zero rather than panicking.
        assert_eq!(format_tool_elapsed(-5.0), "0s");
    }
}
