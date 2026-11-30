use std::collections::HashMap;

use serde_json::Value;
use yew::prelude::*;

/// Render one group, folding step and trajectory diagnostics into one notice
/// at each terminal frame. A live or archived partial turn also shows errors.
pub(crate) fn render_antigravity_turn_parts(frames: impl IntoIterator<Item = Value>) -> Vec<Html> {
    let mut parts = Vec::new();
    let mut failure = TurnFailure::default();
    for frame in coalesce_reply_steps(frames) {
        if let Some(diagnostic) = diagnostic(&frame) {
            failure.record(diagnostic);
        } else if text(&frame, "type") == Some("antigravity_turn_completed") {
            let failed = frame.get("is_error").and_then(Value::as_bool) == Some(true);
            if failed || failure.has_error {
                parts.push(std::mem::take(&mut failure).render(failed, failed.then_some(&frame)));
            }
            if !failed {
                parts.extend(render_antigravity_frame_content(&frame));
            }
        } else {
            parts.extend(render_antigravity_frame_content(&frame));
        }
    }
    if failure.has_error {
        parts.push(failure.render(false, None));
    }
    parts
}

/// The adapter emits the accumulated reply on each update, including the
/// final snapshot. Replace it in place using the harness step identity.
fn coalesce_reply_steps(frames: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut reply_positions = HashMap::new();
    for frame in frames {
        if text(&frame, "type") == Some("antigravity_turn_completed") {
            reply_positions.clear();
        }
        if let Some(key) = reply_step_key(&frame) {
            let position = reply_positions.entry(key).or_insert(parts.len());
            if *position < parts.len() {
                parts[*position] = frame;
                continue;
            }
        }
        parts.push(frame);
    }
    parts
}

fn reply_step_key(frame: &Value) -> Option<(String, u64)> {
    if text(frame, "type") != Some("antigravity_event")
        || text(frame, "event") != Some("step_update")
        || text(frame, "step_kind") != Some("Message")
        || text(frame, "source") != Some("SOURCE_MODEL")
        || text(frame, "target") != Some("TARGET_USER")
        || !text(frame, "text").is_some_and(|s| !s.is_empty())
        || diagnostic(frame).is_some()
    {
        return None;
    }
    let trajectory = text(frame, "trajectory_id").filter(|s| !s.is_empty())?;
    let step = frame.get("step_index")?.as_u64()?;
    Some((trajectory.to_owned(), step))
}

const RETRYABLE_PREFIX: &str = "Encountered retryable error from model provider:";

#[derive(Default)]
struct TurnFailure {
    has_error: bool,
    provider_retryable: bool,
    codes: Vec<String>,
    details: Vec<String>,
}

struct Diagnostic<'a> {
    code: Option<&'a str>,
    messages: [Option<&'a str>; 2],
}

fn diagnostic(value: &Value) -> Option<Diagnostic<'_>> {
    if text(value, "type") != Some("antigravity_event") {
        return None;
    }
    match text(value, "event") {
        Some("step_update") => {
            let error = text(value, "error_message").filter(|s| !s.trim().is_empty());
            (text(value, "step_kind") == Some("Error") || error.is_some()).then(|| Diagnostic {
                code: None,
                messages: [
                    error,
                    text(value, "text")
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| text(value, "text_delta")),
                ],
            })
        }
        Some("trajectory_state_update") => {
            let error = text(value, "error").filter(|s| !s.trim().is_empty());
            let code = text(value, "error_code").filter(|s| !s.trim().is_empty());
            (error.is_some() || code.is_some()).then_some(Diagnostic {
                code,
                messages: [error, None],
            })
        }
        _ => None,
    }
}

/// The executor can wrap a provider error and repeat the exact same error
/// on both sides of a colon. Strip that transport noise before comparing.
fn diagnostic_text(raw: &str) -> &str {
    const HEADLINE: &str = "Agent execution terminated due to error.";
    let trimmed = raw.trim();
    let mut text = trimmed
        .strip_prefix(RETRYABLE_PREFIX)
        .map_or(trimmed, str::trim_start);
    if let Some(rest) = text.strip_prefix(HEADLINE) {
        text = rest.trim();
        if let Some(wrapped) = text.strip_prefix("(\"").and_then(|s| s.strip_suffix("\")")) {
            text = wrapped;
        }
    }
    text = text.strip_prefix("agent executor error: ").unwrap_or(text);
    if let Some((first, second)) = text.split_once(": Error ") {
        if first.strip_prefix("Error ") == Some(second) {
            return first;
        }
    }
    text
}

impl TurnFailure {
    fn record(&mut self, diagnostic: Diagnostic<'_>) {
        self.has_error = true;
        if let Some(code) = diagnostic.code {
            if !self.codes.iter().any(|existing| existing == code) {
                self.codes.push(code.into());
            }
        }
        for raw in diagnostic.messages.into_iter().flatten() {
            self.provider_retryable |= raw.trim_start().starts_with(RETRYABLE_PREFIX);
            let detail = diagnostic_text(raw);
            if !detail.is_empty() && !self.details.iter().any(|existing| existing == detail) {
                self.details.push(detail.into());
            }
        }
    }

    fn render(self, failed: bool, terminal: Option<&Value>) -> Html {
        let headline = if failed {
            "Antigravity turn failed"
        } else {
            "Antigravity error"
        };
        let model = terminal.and_then(|frame| text(frame, "model"));
        let stop = terminal.and_then(|frame| text(frame, "stop_reason"));
        let heading = html! {
            <>
                <strong>{ headline }</strong>
                { for self.codes.iter().map(|code| html! { <code>{ code }</code> }) }
                if let Some(model) = model {
                    <span>{ model }</span>
                }
                if self.provider_retryable {
                    <span>{ "Reported as retryable" }</span>
                }
            </>
        };
        if self.details.is_empty() && stop.is_none() {
            return html! { <div class="antigravity-failure">{ heading }</div> };
        }
        html! {
            <details class="antigravity-failure">
                <summary>{ heading }</summary>
                <div class="antigravity-failure-details">
                    { for self.details.into_iter().map(|detail| html! {
                        <div>{ crate::components::markdown::linkify_urls(&detail) }</div>
                    }) }
                    if let Some(stop) = stop {
                        <div>{ format!("Stop reason: {stop}") }</div>
                    }
                </div>
            </details>
        }
    }
}

pub fn render_antigravity_frame(value: &Value) -> Html {
    let parts = render_antigravity_turn_parts(std::iter::once(value.clone()));
    if parts.is_empty() {
        return html! {};
    }
    html! {
        <div class="claude-message antigravity-message">
            <div class="message-header">
                <span class="message-type-badge antigravity">{ "Antigravity" }</span>
            </div>
            <div class="message-body">{ for parts }</div>
        </div>
    }
}

pub fn render_antigravity_frame_content(value: &Value) -> Option<Html> {
    match value.get("type").and_then(Value::as_str) {
        Some("antigravity_turn_completed") => {
            let model = text(value, "model").unwrap_or("model unknown");
            let stop = text(value, "stop_reason").unwrap_or("complete");
            let is_error = value
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(html! {
                <div class={classes!("antigravity-terminal", is_error.then_some("error"))}>
                    <span>{ model }</span>
                    <span>{ stop }</span>
                </div>
            })
        }
        Some("antigravity_event") => match value.get("event").and_then(Value::as_str) {
            Some("step_update") if is_prompt_echo(value) => None,
            Some("step_update") => Some(render_step_update(value)),
            Some("trajectory_state_update") if is_routine_trajectory(value) => None,
            Some("trajectory_state_update") => Some(render_trajectory_update(value)),
            _ => Some(render_unknown_event(value)),
        },
        _ => None,
    }
}

fn is_prompt_echo(value: &Value) -> bool {
    text(value, "step_kind") == Some("Message")
        && text(value, "source") == Some("SOURCE_USER")
        && matches!(
            text(value, "target"),
            Some("TARGET_MODEL" | "STEP_UPDATE_TARGET_MODEL")
        )
}

fn is_routine_trajectory(value: &Value) -> bool {
    diagnostic(value).is_none()
        && matches!(
            text(value, "state"),
            Some("STATE_RUNNING" | "STATE_FULLY_IDLE")
        )
}

fn render_step_update(value: &Value) -> Html {
    let frame_text = text(value, "text")
        .filter(|s| shared::strings::is_non_empty(s))
        .or_else(|| text(value, "text_delta").filter(|s| shared::strings::is_non_empty(s)));
    let thinking = text(value, "thinking").filter(|s| shared::strings::is_non_empty(s));
    let step_kind = text(value, "step_kind").unwrap_or("Message");
    let error = text(value, "error_message").filter(|s| shared::strings::is_non_empty(s));
    let action = action_summary(value);

    html! {
        <>
            if step_kind != "Message" {
                <div class="antigravity-meta">{ step_kind }</div>
            }
            if let Some(text) = frame_text {
                <div class="antigravity-text">{ crate::components::markdown::render_markdown(text) }</div>
            }
            if let Some(thinking) = thinking {
                <details class="antigravity-thinking">
                    <summary>{ "thinking" }</summary>
                    <pre>{ thinking }</pre>
                </details>
            }
            if let Some(action) = action {
                <pre class="antigravity-action">{ action }</pre>
            }
            if let Some(error) = error {
                <div class="antigravity-error">{ error }</div>
            }
        </>
    }
}

#[derive(serde::Deserialize, Default)]
struct TrajectoryDetails {
    state: Option<String>,
    error: Option<String>,
    error_code: Option<String>,
}

fn render_trajectory_update(value: &Value) -> Html {
    let details: TrajectoryDetails = serde_json::from_value(value.clone()).unwrap_or_default();
    html! {
        <div class="antigravity-trajectory">
            <span>{ details.state.as_deref().map(compact_state).unwrap_or_else(|| "Unknown state".into()) }</span>
            if let Some(code) = details.error_code.filter(|s| !s.is_empty()) {
                <span class="antigravity-error">{ code }</span>
            }
            if let Some(err) = details.error.filter(|s| !s.is_empty()) {
                <span class="antigravity-error">{ err }</span>
            }
        </div>
    }
}

fn render_unknown_event(value: &Value) -> Html {
    let display = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    html! { <pre class="antigravity-action">{ display }</pre> }
}

fn action_summary(value: &Value) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct StepDetails {
        update: antigravity_codes::protocol::StepUpdate,
    }
    let details: StepDetails = serde_json::from_value(value.clone()).ok()?;
    let update = details.update;
    if let Some(command) = update.run_command.and_then(|action| action.command_line) {
        return Some(format!("$ {command}"));
    }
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

fn compact_state(state: &str) -> String {
    state
        .trim_start_matches("STATE_")
        .replace('_', " ")
        .to_ascii_lowercase()
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod typed_activity_tests {
    use super::*;
    #[test]
    fn cumulative_replies_keep_one_snapshot_per_step_and_turn() {
        let reply = |trajectory: &str, step: u64, text: &str| {
            serde_json::json!({
                "type": "antigravity_event",
                "event": "step_update",
                "step_kind": "Message",
                "source": "SOURCE_MODEL",
                "target": "TARGET_USER",
                "trajectory_id": trajectory,
                "step_index": step,
                "text": text,
            })
        };
        let first = reply("main", 5, "Why do programmers prefer dark mode?");
        let full = reply(
            "main",
            5,
            "Why do programmers prefer dark mode?\n\nBecause light attracts bugs.",
        );
        let distinct = reply("child", 5, "A separate reply");
        let done = serde_json::json!({"type": "antigravity_turn_completed"});
        assert_eq!(
            coalesce_reply_steps([
                first,
                distinct.clone(),
                full.clone(),
                full.clone(),
                done.clone(),
                full.clone(),
            ]),
            vec![full.clone(), distinct, done, full],
        );
    }

    #[test]
    fn repeated_failure_frames_fold_into_one_notice() {
        let detail = "Error 404, Message: model unavailable, Status: NOT_FOUND";
        let step = serde_json::json!({
            "type": "antigravity_event",
            "event": "step_update",
            "step_kind": "Error",
            "text": format!("Agent execution terminated due to error. (\"agent executor error: {detail}: {detail}\")"),
            "error_message": "Agent execution terminated due to error."
        });
        let trajectory = serde_json::json!({
            "type": "antigravity_event",
            "event": "trajectory_state_update",
            "state": "STATE_FULLY_IDLE",
            "error_code": "NOT_FOUND",
            "error": format!("{detail}: {detail}")
        });
        let terminal = serde_json::json!({
            "type": "antigravity_turn_completed",
            "model": "provider-model",
            "is_error": true
        });

        let mut failure = TurnFailure::default();
        failure.record(diagnostic(&step).unwrap());
        failure.record(diagnostic(&trajectory).unwrap());
        assert_eq!(failure.codes, ["NOT_FOUND"]);
        assert_eq!(failure.details, [detail]);
        assert_eq!(
            render_antigravity_turn_parts([step, trajectory, terminal.clone(), terminal]).len(),
            2,
            "each failed turn gets one notice"
        );
    }

    #[test]
    fn repeated_retryable_provider_events_fold_before_completion() {
        let detail = "Error 503, Message: high demand, Status: UNAVAILABLE";
        let step = serde_json::json!({
            "type": "antigravity_event",
            "event": "step_update",
            "step_kind": "Error",
            "text": format!(
                "{RETRYABLE_PREFIX} Agent execution terminated due to error. (\"{detail}: {detail}\")"
            ),
            "error_message": format!("{RETRYABLE_PREFIX} Agent execution terminated due to error.")
        });
        let mut failure = TurnFailure::default();
        for _ in 0..4 {
            failure.record(diagnostic(&step).unwrap());
        }
        assert!(failure.provider_retryable);
        assert_eq!(failure.details, [detail]);
        assert_eq!(
            render_antigravity_turn_parts(std::iter::repeat_n(step, 4)).len(),
            1
        );
    }

    #[test]
    fn filters_prompt_echo_and_routine_state_without_filtering_model_replies() {
        let mut message = serde_json::json!({
            "type": "antigravity_event",
            "event": "step_update",
            "step_kind": "Message",
            "source": "SOURCE_USER",
            "target": "TARGET_MODEL",
            "text": "hello"
        });
        assert!(render_antigravity_frame_content(&message).is_none());
        message["source"] = serde_json::json!("SOURCE_MODEL");
        assert!(!is_prompt_echo(&message));

        let mut state = serde_json::json!({
            "type": "antigravity_event",
            "event": "trajectory_state_update",
            "state": "STATE_RUNNING"
        });
        assert!(render_antigravity_frame_content(&state).is_none());
        state["error_code"] = serde_json::json!("NOT_FOUND");
        assert!(!is_routine_trajectory(&state));
    }

    #[test]
    fn url_fetch_summary_accepts_typed_camel_and_snake_case() {
        for wire in [
            r#"{"update":{"readUrlContent":{"url":"https://example.com","title":"Reference"}}}"#,
            r#"{"update":{"read_url_content":{"url":"https://example.com","title":"Reference"}}}"#,
        ] {
            assert_eq!(
                action_summary(&serde_json::from_str(wire).unwrap()).as_deref(),
                Some("fetch: Reference (https://example.com)")
            );
        }
    }
    #[test]
    fn trajectory_keeps_machine_error_code_without_human_message() {
        let details: TrajectoryDetails =
            serde_json::from_str(r#"{"state":"CANCELLED","error_code":"CAPACITY_UNAVAILABLE"}"#)
                .unwrap();
        assert_eq!(details.error_code.as_deref(), Some("CAPACITY_UNAVAILABLE"));
        assert!(details.error.is_none());
    }
}
