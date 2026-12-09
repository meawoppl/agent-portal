use serde_json::Value;
use shared::{api::ScheduledReportStatus, AgentType};
use uuid::Uuid;

// Use completed assistant content only. In particular, user echoes, tool
// output and streaming fragments cannot satisfy the report.
pub(super) fn from_output(
    agent: AgentType,
    event: &Value,
) -> Option<(Uuid, ScheduledReportStatus)> {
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
    let line = text.as_str()?.trim_end().lines().next_back()?;
    let rest = line.strip_prefix("PORTAL_SCHEDULE_REPORT ")?;
    let (id, status) = rest.split_once(' ')?;
    let status = match status {
        "success" => ScheduledReportStatus::Success,
        "failure" => ScheduledReportStatus::Failure,
        _ => return None,
    };
    Some((id.parse().ok()?, status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            Some((seen, ScheduledReportStatus::Success)) if seen == id)
        );
        assert!(from_output(AgentType::Codex, &output("item.updated", line.clone())).is_none());
        assert!(from_output(
            AgentType::Codex,
            &output("item.completed", format!("{line}\nMore"))
        )
        .is_none());
    }
}
