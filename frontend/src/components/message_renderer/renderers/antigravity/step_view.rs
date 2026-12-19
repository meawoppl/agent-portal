//! Decode trajectory snapshots into the fields displayed by the transcript.
use serde_json::Value;

#[derive(Default)]
pub(super) struct StepView {
    pub command: Option<CommandView>,
    pub action: Option<String>,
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
            let command = update.run_command.take().map(|run| CommandView {
                command_line: run.command_line,
                combined_output: run.combined_output,
                exit_code: run.exit_code,
            });
            StepView {
                command,
                action: action_summary(update),
            }
        })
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
