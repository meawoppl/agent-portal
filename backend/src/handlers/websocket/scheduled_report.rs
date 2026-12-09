use serde_json::Value;
use shared::{api::ScheduledReportStatus, AgentType};
use uuid::Uuid;

// Use completed assistant content only. In particular, user echoes, tool
// output and streaming fragments cannot satisfy the report. The caller gates
// this path on live run tracking; a backend restart drops that tracking.
pub(super) fn from_output(
    agent: AgentType,
    event: &Value,
) -> Option<(Uuid, ScheduledReportStatus, &str)> {
    let kind = event.get("type").and_then(Value::as_str);
    let text = match agent {
        AgentType::Claude if kind == Some("assistant") => event
            .pointer("/message/content")?
            .as_array()?
            .last()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))?
            .get("text")?,
        AgentType::Codex
            if kind == Some("item.completed")
                && event.pointer("/item/type")?.as_str()? == "agent_message" =>
        {
            event.pointer("/item/text")?
        }
        AgentType::Muse if event.get("payload_type")?.as_str()? == "run.terminal.completed" => {
            event.pointer("/payload/text")?
        }
        AgentType::Antigravity
            if kind == Some("antigravity_event")
                && event["event"] == "step_update"
                && event["step_kind"] == "Message"
                && event["source"] == "SOURCE_MODEL"
                && event["target"] == "TARGET_USER"
                && event["is_main"] == true
                && event["is_final"] == true =>
        {
            event.get("text")?
        }
        _ => return None,
    };
    let text = text.as_str()?.trim_end();
    let line = text.lines().next_back()?;
    let summary = text.strip_suffix(line)?.trim();
    let rest = line.strip_prefix("PORTAL_SCHEDULE_REPORT ")?;
    let (id, status) = rest.split_once(' ')?;
    let status = match status {
        "success" => ScheduledReportStatus::Success,
        "failure" => ScheduledReportStatus::Failure,
        _ => return None,
    };
    Some((id.parse().ok()?, status, summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_visible_bot_reply_shapes_from_all_four_harnesses() {
        let id = Uuid::new_v4();
        let line = format!("PORTAL_SCHEDULE_REPORT {id} failure");
        for (agent, event) in [
            (
                AgentType::Claude,
                json!({"type":"assistant","message":{"content":[{"type":"text","text":line}]}}),
            ),
            (
                AgentType::Codex,
                json!({"type":"item.completed","item":{"type":"agent_message","text":line}}),
            ),
            (
                AgentType::Muse,
                json!({"payload_type":"run.terminal.completed","payload":{"text":line}}),
            ),
            (
                AgentType::Antigravity,
                json!({"type":"antigravity_event","event":"step_update",
                "step_kind":"Message","source":"SOURCE_MODEL","target":"TARGET_USER",
                "is_main": true, "is_final": true, "text":line}),
            ),
        ] {
            assert!(
                matches!(from_output(agent, &event), Some((seen, ScheduledReportStatus::Failure, "")) if seen == id)
            );
        }
        assert!(from_output(
            AgentType::Codex,
            &json!({
                "type":"item.completed","item":{"type":"command_execution","text":line}
            })
        )
        .is_none());
    }

    #[test]
    fn accepts_only_an_exact_last_line_of_assistant_content() {
        let id = Uuid::new_v4();
        let line = format!("PORTAL_SCHEDULE_REPORT {id} success");
        let output = |kind, text: String| {
            json!({
                "type":kind, "item":{"type":"agent_message", "text":text}
            })
        };
        assert!(
            matches!(from_output(AgentType::Codex, &output("item.completed", format!("Done.\n{line}"))),
            Some((seen, ScheduledReportStatus::Success, "Done.")) if seen == id)
        );
        assert!(from_output(AgentType::Codex, &output("item.updated", line.clone())).is_none());
        assert!(from_output(
            AgentType::Codex,
            &output("item.completed", format!("{line}\nMore"))
        )
        .is_none());
    }
}
