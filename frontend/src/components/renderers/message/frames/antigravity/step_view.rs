//! Decode trajectory snapshots into the fields displayed by the transcript.
use serde_json::Value;

#[derive(Default)]
pub(super) struct StepView {
    pub command: Option<CommandView>,
    pub action: Option<String>,
    /// The tool the step's payload calls, when it carries one.
    pub tool: Option<&'static str>,
    /// The tool payload as pretty JSON, step identity and prose removed. Any
    /// result the payload carries (listed files, a viewed range) is part of
    /// it. `McpTool` has no result field at all, so an MCP card shows only
    /// its arguments; that is the protocol, not a missing output.
    pub arguments: Option<String>,
}

impl StepView {
    pub fn tool(&self) -> Option<&'static str> {
        self.tool
    }
}

pub(super) struct CommandView {
    pub command_line: Option<String>,
    pub combined_output: Option<String>,
    pub exit_code: Option<i32>,
}
pub(super) fn parse_step_details(value: &Value) -> Option<StepView> {
    #[derive(serde::Deserialize)]
    struct StepDetails {
        update: antigravity_codes::protocol::StepUpdate,
    }
    serde_json::from_value::<StepDetails>(value.clone())
        .ok()
        .map(|details| {
            let mut update = details.update;
            let tool = tool_name(&update);
            let arguments = tool.and_then(|_| arguments(&update));
            let command = update.run_command.take().map(|run| CommandView {
                command_line: run.command_line,
                combined_output: run.combined_output,
                exit_code: run.exit_code,
            });
            StepView {
                command,
                action: action_summary(update),
                tool,
                arguments,
            }
        })
}

fn tool_name(update: &antigravity_codes::protocol::StepUpdate) -> Option<&'static str> {
    [
        (update.run_command.is_some(), "RunCommand"),
        (update.view_file.is_some(), "ViewFile"),
        (update.edit_file.is_some(), "EditFile"),
        (update.create_file.is_some(), "CreateFile"),
        (update.list_directory.is_some(), "ListDirectory"),
        (update.search_directory.is_some(), "SearchDirectory"),
        (update.find_file.is_some(), "FindFile"),
        (update.read_url_content.is_some(), "ReadUrlContent"),
        (update.search_web.is_some(), "SearchWeb"),
        (update.mcp_tool.is_some(), "McpTool"),
        (update.custom_tool.is_some(), "CustomTool"),
        (update.invoke_subagent.is_some(), "InvokeSubagent"),
        (update.generate_image.is_some(), "GenerateImage"),
        (update.skill_lookup.is_some(), "SkillLookup"),
        (update.run_workflow.is_some(), "RunWorkflow"),
    ]
    .into_iter()
    .find_map(|(present, name)| present.then_some(name))
}

/// The update's payloads, without the step identity, state, prose and error
/// that the card already shows.
fn arguments(update: &antigravity_codes::protocol::StepUpdate) -> Option<String> {
    let mut payload = update.clone();
    payload.cascade_id = None;
    payload.trajectory_id = None;
    payload.parent_trajectory_id = None;
    payload.step_index = None;
    payload.state = None;
    payload.source = None;
    payload.target = None;
    payload.error_message = None;
    payload.thinking = None;
    payload.thinking_delta = None;
    payload.text = None;
    payload.text_delta = None;
    serde_json::to_string_pretty(&payload).ok()
}

fn action_summary(update: antigravity_codes::protocol::StepUpdate) -> Option<String> {
    if let Some(action) = update.read_url_content {
        return match (
            action.title.filter(|s| !s.is_empty()),
            action.url.filter(|s| !s.is_empty()),
        ) {
            (Some(title), Some(url)) => Some(format!("fetch: {title} ({url})")),
            (Some(title), None) => Some(format!("fetch: {title}")),
            (None, Some(url)) => Some(format!("fetch: {url}")),
            (None, None) => Some("fetch URL content".into()),
        };
    }
    for (label, value) in [
        ("view", update.view_file.and_then(|a| a.file_path)),
        ("edit", update.edit_file.and_then(|a| a.file_path)),
        ("create", update.create_file.and_then(|a| a.file_path)),
        ("list", update.list_directory.and_then(|a| a.directory_path)),
        ("search", update.search_directory.and_then(|a| a.query)),
        ("find", update.find_file.and_then(|a| a.query)),
    ] {
        if let Some(value) = value.filter(|s| !s.is_empty()) {
            return Some(format!("{label}: {value}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_command_and_result_fields_in_both_record_shapes() {
        for update in [
            json!({"run_command":{"command_line":"date","combined_output":"Monday","exit_code":0}}),
            json!({"runCommand":{"commandLine":"date","combinedOutput":"Monday","exitCode":0}}),
        ] {
            let frame = json!({"update":update});
            let command = parse_step_details(&frame).and_then(|step| step.command);
            assert_eq!(
                command.as_ref().map(|c| (
                    c.command_line.as_deref(),
                    c.combined_output.as_deref(),
                    c.exit_code
                )),
                Some((Some("date"), Some("Monday"), Some(0)))
            );
        }
    }
}
