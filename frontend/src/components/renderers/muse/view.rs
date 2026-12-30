//! Project provider journal payloads into Portal rendering data.
use super::task_tree::ToolOutcome;

pub(super) struct CommandResult {
    pub command: String,
    pub description: String,
    pub exit_code: i32,
    pub terminal_status: String,
    pub output: String,
    pub truncated: bool,
}
/// Recognize a command-execution `text` payload. Cheap guard first (only a JSON
/// object can be one), then use muse-codes' provider-owned typed binding. The
/// non-empty command guard prevents a stray future JSON blob from being drawn
/// as a shell command.
pub(super) fn parse_command_result(text: &str) -> Option<CommandResult> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    serde_json::from_str::<muse_codes::CommandResult>(trimmed)
        .ok()
        .filter(|c| crate::utils::is_non_blank(&c.command))
        .map(|c| CommandResult {
            command: c.command,
            description: c.description,
            exit_code: c.exit_code,
            terminal_status: c.terminal_status,
            output: c.output,
            truncated: c.truncated,
        })
}

pub(super) fn tool_outcome(value: &serde_json::Value) -> Option<ToolOutcome> {
    let muse_codes::MusePayload::ToolResult(payload) =
        muse_codes::MusePayload::from_parts("tool.result", value.clone()).ok()?
    else {
        return None;
    };
    Some(ToolOutcome {
        call_id: payload.call_id.clone(),
        tool_name: payload.tool_name().map(str::to_string),
        outcome: payload.outcome().map(str::to_string),
        text: payload.text.clone(),
        edit_path: payload
            .edit_facts
            .as_ref()
            .and_then(|facts| facts.get("path")?.as_str().map(str::to_owned)),
    })
}
/// Typed envelope for the frontend's `muse_record` wire frame.
/// The backend lifts `MuseRecord.payload_type` + `payload` into a `type:
/// "muse_record"` envelope (`muse-session-lib/src/classifier.rs::to_event`);
/// this mirrors that envelope without `serde_json::Value` pokes.
#[derive(serde::Deserialize)]
struct MuseActivityEnvelope {
    #[serde(rename = "type")]
    kind: String,
    payload_type: String,
    payload: serde_json::Value,
}

pub(crate) enum MuseActivity {
    Assistant,
    Error,
    Result,
    Suppressed,
}
pub(crate) fn classify_activity(output: &str) -> Option<MuseActivity> {
    let env = serde_json::from_str::<MuseActivityEnvelope>(output).ok()?;
    if env.kind != "muse_record" {
        return None;
    }
    let payload_type = env.payload_type;
    let typed = muse_codes::MusePayload::from_parts(&payload_type, env.payload).ok()?;
    match typed {
        muse_codes::MusePayload::TaskStreamLinked(_) => Some(MuseActivity::Assistant),
        muse_codes::MusePayload::TaskLifecycle(lc) => match lc.event {
            muse_codes::TaskLifecycleEvent::Failed { .. }
            | muse_codes::TaskLifecycleEvent::Rejected { .. }
            | muse_codes::TaskLifecycleEvent::Cancelled { .. } => Some(MuseActivity::Error),
            // `completed` is a task terminal but not a turn terminal — keep
            // it as assistant-blue so the rail doesn't strobe orange on
            // every tool-task; the turn's `run.terminal.completed` provides
            // the single orange tick.
            muse_codes::TaskLifecycleEvent::Completed { .. } => Some(MuseActivity::Assistant),
            _ => Some(MuseActivity::Assistant),
        },
        muse_codes::MusePayload::ToolResult(tr) => match tr.outcome() {
            Some("failure") => Some(MuseActivity::Error),
            _ => Some(MuseActivity::Assistant),
        },
        muse_codes::MusePayload::RunTerminal(rt) => {
            if rt.terminal == "completed" {
                Some(MuseActivity::Result)
            } else {
                Some(MuseActivity::Error)
            }
        }
        // Bookkeeping / streaming frames — no tick, distinct from "not a
        // muse_record" (which returns None and falls through to Unknown gray).
        muse_codes::MusePayload::ModelConfigured(_)
        | muse_codes::MusePayload::RunStarted(_)
        | muse_codes::MusePayload::RunUsage(_)
        | muse_codes::MusePayload::CommandAccepted(_)
        | muse_codes::MusePayload::SessionRunLinked(_)
        | muse_codes::MusePayload::TurnInputUser(_)
        | muse_codes::MusePayload::RunOutputDelta(_)
        | muse_codes::MusePayload::Unknown { .. } => Some(MuseActivity::Suppressed),
    }
}
