#[cfg(test)]
mod parity_tests;
mod step_view;
use std::collections::HashMap;
use step_view::parse_step_details;

use serde_json::Value;
use uuid::Uuid;
use yew::prelude::*;

/// Render one group as transcript parts, each a complete
/// `grouped-message-part`. Consecutive visible thinking folds into one
/// thinking row ahead of what it led to, each tool step is one compact card at
/// its latest state, and step and trajectory diagnostics fold into one notice
/// at each terminal frame. A live or archived partial turn also shows errors.
pub(crate) fn render_antigravity_turn_parts(
    frames: impl IntoIterator<Item = Value>,
    session_id: Uuid,
) -> Vec<Html> {
    let frames = coalesce_steps(frames);
    let last_terminal = frames.iter().rposition(is_terminal);
    let turn_tokens = turn_thinking_tokens(&frames);
    let mut parts = Vec::new();
    let mut thinking = ThinkingFold::default();
    let mut failure = TurnFailure::default();
    let mut actions = ActionRun::default();
    for (index, frame) in frames.iter().enumerate() {
        let turn_ended = last_terminal.is_some_and(|last| index < last);
        thinking.turn_tokens = turn_tokens[index];
        if let Some(diagnostic) = diagnostic(frame) {
            actions.flush(&mut parts);
            failure.record(diagnostic);
        } else if is_terminal(frame) {
            actions.flush(&mut parts);
            thinking.flush(&mut parts, true);
            thinking.finish_turn(&mut parts, index);
            let failed = frame.get("is_error").and_then(Value::as_bool) == Some(true);
            if failed || failure.has_error {
                parts.push(part(
                    std::mem::take(&mut failure).render(failed, failed.then_some(frame)),
                ));
            }
            if !failed {
                parts.extend(render_antigravity_frame_content(frame, session_id).map(part));
            }
        } else if is_step_update(frame) {
            if is_model_input_message(frame) {
                continue;
            }
            let step = StepParts::of(frame, turn_ended, session_id);
            if let Some(text) = step.thinking {
                actions.flush(&mut parts);
                thinking.add(frame, text, step.thinking_done);
            }
            if let Some(body) = step.body {
                thinking.flush(&mut parts, true);
                if let Some(action) = step.action {
                    actions.add(action, text(frame, "trajectory_id"), body, &mut parts);
                } else {
                    actions.flush(&mut parts);
                    parts.push(part(body));
                }
            }
        } else if let Some(content) = render_antigravity_frame_content(frame, session_id) {
            actions.flush(&mut parts);
            thinking.flush(&mut parts, true);
            parts.push(part(content));
        }
    }
    actions.flush(&mut parts);
    thinking.flush(&mut parts, false);
    if failure.has_error {
        parts.push(part(failure.render(false, None)));
    }
    parts
}

/// Only completed file operations fold. Running or failed cards stay visible.
#[derive(Default)]
struct ActionRun<'a> {
    trajectory: Option<&'a str>,
    cards: Vec<(&'static str, Html)>,
}

impl<'a> ActionRun<'a> {
    fn add(
        &mut self,
        action: &'static str,
        trajectory: Option<&'a str>,
        card: Html,
        parts: &mut Vec<Html>,
    ) {
        if self.trajectory != trajectory {
            self.flush(parts);
        }
        self.trajectory = trajectory;
        self.cards.push((action, card));
    }

    fn flush(&mut self, parts: &mut Vec<Html>) {
        if self.cards.len() < 2 {
            if let Some((_, card)) = self.cards.pop() {
                parts.push(part(card));
            }
            return;
        }
        let summary = [("read", "reads"), ("search", "searches"), ("edit", "edits")]
            .into_iter()
            .filter_map(|(label, plural)| {
                let n = self
                    .cards
                    .iter()
                    .filter(|(action, _)| *action == label)
                    .count();
                (n > 0).then(|| format!("{n} {}", if n == 1 { label } else { plural }))
            })
            .collect::<Vec<_>>()
            .join(" · ");
        parts.push(part(html! {
            <details class="antigravity-action-group">
                <summary>{summary}</summary>
                {for self.cards.drain(..).map(|(_, card)| card)}
            </details>
        }));
    }
}

fn part(content: Html) -> Html {
    html! { <div class="grouped-message-part">{ content }</div> }
}

fn is_terminal(frame: &Value) -> bool {
    text(frame, "type") == Some("antigravity_turn_completed")
}

fn is_step_update(frame: &Value) -> bool {
    text(frame, "type") == Some("antigravity_event") && text(frame, "event") == Some("step_update")
}

/// Whether a step kind is a tool call rather than a reply or a diagnostic.
fn is_tool_kind(kind: &str) -> bool {
    !matches!(kind, "Message" | "Error")
}

/// A tool call, by kind or by payload: an update that carries an error object
/// classifies as `Error` even when it also carries the tool's payload.
fn is_tool_step(frame: &Value) -> bool {
    text(frame, "step_kind").is_some_and(is_tool_kind)
        || parse_step_details(frame).is_some_and(|step| step.tool().is_some())
}

/// For each frame, the reasoning tokens of the turn it belongs to: the count
/// on the turn's terminal frame, when it reported a positive one. A turn
/// still running has no count yet.
fn turn_thinking_tokens(frames: &[Value]) -> Vec<Option<i64>> {
    let mut counts = vec![None; frames.len()];
    let mut current = None;
    for (index, frame) in frames.iter().enumerate().rev() {
        if is_terminal(frame) {
            current = frame
                .get("thinking_tokens")
                .and_then(Value::as_i64)
                .filter(|tokens| *tokens > 0);
        }
        counts[index] = current;
    }
    counts
}

/// Visible thinking from consecutive steps, shown as one thinking row in the
/// Claude and Codex style. Steps carry no token count or duration, so a row
/// shows neither. The provider reports reasoning tokens only per turn; that
/// count appears once, on the turn's first thinking row, or on a row of its
/// own when the turn showed no thinking.
#[derive(Default)]
struct ThinkingFold {
    key: Option<String>,
    texts: Vec<String>,
    done: bool,
    turn_tokens: Option<i64>,
    count_shown: bool,
}

impl ThinkingFold {
    fn add(&mut self, frame: &Value, thinking: String, done: bool) {
        self.key.get_or_insert_with(|| {
            format!(
                "thinking-{}-{}",
                text(frame, "trajectory_id").unwrap_or_default(),
                frame.get("step_index").and_then(Value::as_u64).unwrap_or(0)
            )
        });
        self.texts.push(thinking);
        self.done = done;
    }

    /// Emit the pending row. `followed` means something came after it, so the
    /// thinking it shows has finished.
    fn flush(&mut self, parts: &mut Vec<Html>, followed: bool) {
        let Some(key) = self.key.take() else {
            return;
        };
        let tokens = self.take_count();
        self.push(parts, key, tokens, followed || self.done);
        self.done = false;
    }

    /// Close the turn: show its count on a row of its own if no thinking row
    /// carried it.
    fn finish_turn(&mut self, parts: &mut Vec<Html>, index: usize) {
        if let Some(tokens) = self.take_count() {
            self.push(parts, format!("thinking-turn-{index}"), Some(tokens), true);
        }
        self.count_shown = false;
    }

    fn take_count(&mut self) -> Option<i64> {
        if self.count_shown {
            return None;
        }
        self.count_shown = self.turn_tokens.is_some();
        self.turn_tokens
    }

    fn push(&mut self, parts: &mut Vec<Html>, key: String, tokens: Option<i64>, completed: bool) {
        let run = super::super::group_renderer::ThinkingRun {
            tokens,
            completed,
            duration_ms: None,
            texts: std::mem::take(&mut self.texts),
            last: 0,
            ends_with_estimate: false,
        };
        parts.push(super::super::group_renderer::thinking_line(
            key, &run, false,
        ));
    }
}

/// The adapter re-emits a step's full snapshot on every update: a reply as
/// its text accumulates, a tool call on each state change (active … done or
/// error). Merge each step into its first position using the harness step
/// identity so it shows once, at its latest state. A tool step's failure
/// stays on its card. Other error steps are left alone; they fold into the
/// turn's failure notice.
fn coalesce_steps(frames: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::new();
    let mut step_positions = HashMap::new();
    for frame in frames {
        if is_terminal(&frame) {
            step_positions.clear();
        }
        if let Some(key) = step_key(&frame) {
            if diagnostic(&frame).is_some() {
                let tool = step_positions
                    .get(&key)
                    .filter(|&&position| is_tool_step(&parts[position]));
                if let Some(&position) = tool {
                    merge_snapshot(&mut parts[position], frame);
                    continue;
                }
            } else {
                let position = *step_positions.entry(key).or_insert(parts.len());
                if position < parts.len() {
                    merge_snapshot(&mut parts[position], frame);
                    continue;
                }
            }
        }
        parts.push(frame);
    }
    parts
}

/// Compact before budgeting. Raw rows have already passed replay deduplication.
pub(crate) fn push_tool_snapshot(
    buffer: &mut Vec<super::super::RenderedMessage>,
    next: super::super::RenderedMessage,
) {
    if let Some(last) = buffer.last_mut() {
        if let Some(merged) = merged_adjacent_tool(last.content(), next.content()) {
            let mut replacement = super::super::RenderedMessage::new(merged, last.meta.clone());
            if next.is_live() || last.is_live() {
                replacement = replacement.into_live();
            }
            *last = replacement;
            return;
        }
    }
    buffer.push(next);
}

fn merged_adjacent_tool(last: &str, next: &str) -> Option<String> {
    let later: Value = serde_json::from_str(next).ok()?;
    let key = shared::render_budget::tool_snapshot_key(&later)?;
    let mut earlier: Value = serde_json::from_str(last).ok()?;
    if shared::render_budget::tool_snapshot_key(&earlier) != Some(key) {
        return None;
    }
    merge_snapshot(&mut earlier, later);
    serde_json::to_string(&earlier).ok()
}

/// Overlay a later snapshot of a step onto an earlier one. A later snapshot
/// can be sparse: `update` is the raw latest harness update, so a state-only
/// `STATE_DONE` carries no tool payload, and `step_kind`, recomputed from that
/// payload, falls back to `Message`; one carrying an error object classifies
/// as `Error`. Empty or missing values therefore never erase earlier content,
/// and a tool kind is not downgraded to `Message` or `Error`.
fn merge_snapshot(earlier: &mut Value, later: Value) {
    let earlier_kind = text(earlier, "step_kind")
        .filter(|kind| is_tool_kind(kind))
        .map(str::to_owned);
    merge_values(earlier, later);
    if let (Some(kind), Some(map)) = (earlier_kind, earlier.as_object_mut()) {
        if map
            .get("step_kind")
            .and_then(Value::as_str)
            .is_some_and(|later| !is_tool_kind(later))
        {
            map.insert("step_kind".into(), Value::String(kind));
        }
    }
}

/// Overlay `later` onto `earlier`, keeping what a sparse snapshot leaves out.
/// The wrapper writes an absent state, source or target as its
/// `*_UNSPECIFIED` default, so that never erases a known one; and a step once
/// final stays final. An empty list never replaces a filled one: tool results
/// only grow, so a later snapshot cannot clear a list.
fn merge_values(earlier: &mut Value, later: Value) {
    match (earlier, later) {
        (Value::Object(into), Value::Object(from)) => {
            for (key, value) in from {
                let unspecified = matches!(key.as_str(), "state" | "source" | "target")
                    && value.as_str().is_some_and(|s| s.ends_with("_UNSPECIFIED"));
                match into.get_mut(&key) {
                    Some(Value::Bool(true)) if key == "is_final" => {}
                    Some(_) if unspecified => {}
                    Some(existing) => merge_values(existing, value),
                    None => {
                        into.insert(key, value);
                    }
                }
            }
        }
        (_, Value::Null) => {}
        (_, Value::String(s)) if s.is_empty() => {}
        (_, Value::Array(items)) if items.is_empty() => {}
        (earlier, later) => *earlier = later,
    }
}

/// The harness identity of a step update. The adapter writes a missing
/// `stepIndex` as step zero, so a raw update that names its trajectory but no
/// index has no identity; otherwise an unrelated error would merge into the
/// turn's first step. A missing trajectory is written as `""`, which the
/// wrapper check already rejects.
fn step_key(frame: &Value) -> Option<(String, u64)> {
    if !is_step_update(frame) {
        return None;
    }
    if let Some(update) = frame.get("update") {
        if update.get("trajectoryId").is_some() && update.get("stepIndex").is_none() {
            return None;
        }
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
        // A failed tool call stays on its own card.
        Some("step_update") if is_tool_step(value) => None,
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
///
/// The step copy arrives Go-quoted (`("…")`, newlines as `\n`) while the
/// trajectory copy carries real newlines, so the quoted form is unescaped or
/// the two would never compare equal. A Google API error's trailing
/// `, Details: [map[…]]` dump of its structured details is dropped: the
/// message, status and retry hint before it are what a reader needs.
fn diagnostic_text(raw: &str) -> String {
    const HEADLINE: &str = "Agent execution terminated due to error.";
    let trimmed = raw.trim();
    let mut text = trimmed
        .strip_prefix(RETRYABLE_PREFIX)
        .map_or(trimmed, str::trim_start);
    let mut quoted = false;
    if let Some(rest) = text.strip_prefix(HEADLINE) {
        text = rest.trim();
        if let Some(wrapped) = text.strip_prefix("(\"").and_then(|s| s.strip_suffix("\")")) {
            text = wrapped;
            quoted = true;
        }
    }
    let unescaped;
    if quoted {
        unescaped = unescape_go_quoted(text);
        text = &unescaped;
    }
    text = text.strip_prefix("agent executor error: ").unwrap_or(text);
    if let Some((first, second)) = text.split_once(": Error ") {
        if first.strip_prefix("Error ") == Some(second) {
            text = first;
        }
    }
    strip_go_details(text.trim()).trim().to_string()
}

/// Cut the structured tail of a Google API error: text that opens with a
/// numeric `Error NNN,` and ends in Go's `, Details: [map[…]]` dump. Anything
/// else is returned whole, so ordinary diagnostics are never truncated.
fn strip_go_details(text: &str) -> &str {
    let numeric_error = text
        .strip_prefix("Error ")
        .and_then(|rest| rest.split_once(','))
        .is_some_and(|(code, _)| !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()));
    if !numeric_error || !text.ends_with("]]") {
        return text;
    }
    text.find(", Details: [map[").map_or(text, |at| &text[..at])
}

/// Undo Go's `%q` escaping for the characters it uses in error text.
fn unescape_go_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other @ ('"' | '\\' | '\'')) => out.push(other),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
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
            if !detail.is_empty() && !self.details.contains(&detail) {
                self.details.push(detail);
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

pub fn render_antigravity_frame(value: &Value, session_id: Uuid) -> Html {
    let parts = render_antigravity_turn_parts(std::iter::once(value.clone()), session_id);
    if parts.is_empty() {
        return html! {};
    }
    html! {
        <div class="claude-message assistant-message">
            <div class="message-header">
                <span class="message-type-badge assistant">{ "Antigravity" }</span>
            </div>
            <div class="message-body">{ for parts }</div>
        </div>
    }
}

pub fn render_antigravity_frame_content(value: &Value, session_id: Uuid) -> Option<Html> {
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
            Some("step_update") if is_model_input_message(value) => None,
            Some("step_update") => {
                let step = StepParts::of(value, false, session_id);
                let mut parts = Vec::new();
                if let Some(thinking) = step.thinking {
                    let mut fold = ThinkingFold::default();
                    fold.add(value, thinking, step.thinking_done);
                    fold.flush(&mut parts, step.body.is_some());
                }
                parts.extend(step.body);
                (!parts.is_empty()).then(|| html! { <>{ for parts }</> })
            }
            Some("trajectory_state_update") if is_routine_trajectory(value) => None,
            Some("trajectory_state_update") => Some(render_trajectory_update(value)),
            _ => Some(render_unknown_event(value)),
        },
        _ => None,
    }
}

fn is_model_input_message(value: &Value) -> bool {
    text(value, "step_kind") == Some("Message")
        && matches!(
            text(value, "source"),
            Some(
                "SOURCE_USER"
                    | "SOURCE_SYSTEM"
                    | "STEP_UPDATE_SOURCE_USER"
                    | "STEP_UPDATE_SOURCE_SYSTEM"
            )
        )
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

/// A step's visible pieces: its thinking, which joins the turn's thinking
/// row, and its body, a reply or a tool card.
struct StepParts {
    action: Option<&'static str>,
    thinking: Option<String>,
    thinking_done: bool,
    body: Option<Html>,
}

impl StepParts {
    /// `turn_ended` means a terminal frame follows, so a step still marked
    /// active will get no further update.
    fn of(frame: &Value, turn_ended: bool, session_id: Uuid) -> Self {
        let thinking = non_blank(frame, "thinking").map(str::to_owned);
        let state = text(frame, "state").unwrap_or_default();
        let (action, body) = if is_tool_step(frame) {
            let (action, card) = render_tool_card(frame, turn_ended);
            (action, Some(card))
        } else {
            (None, render_reply(frame, session_id))
        };
        StepParts {
            action,
            thinking,
            thinking_done: turn_ended || matches!(state, "STATE_DONE" | "STATE_ERROR"),
            body,
        }
    }
}

fn non_blank<'a>(frame: &'a Value, key: &str) -> Option<&'a str> {
    text(frame, key).filter(|s| shared::strings::is_non_empty(s))
}

fn render_reply(frame: &Value, session_id: Uuid) -> Option<Html> {
    let reply = non_blank(frame, "text").or_else(|| non_blank(frame, "text_delta"));
    let kind = text(frame, "step_kind").filter(|kind| *kind != "Message");
    if reply.is_none() && kind.is_none() {
        return None;
    }
    Some(html! {
        <>
            if let Some(kind) = kind {
                <div class="antigravity-meta">{ kind }</div>
            }
            if let Some(reply) = reply {
                <div class="antigravity-text">{ crate::components::markdown::render_markdown_for_session(reply, session_id) }</div>
            }
        </>
    })
}

/// Where a tool call stands, from its state, error and exit code.
#[derive(Debug, PartialEq)]
enum ToolStatus {
    Running,
    Completed,
    /// Done, but nothing says whether it succeeded (a command without an
    /// exit code).
    Finished,
    Failed(String),
    /// The turn ended while the step was still marked active.
    NoResult,
}

impl ToolStatus {
    fn of(frame: &Value, exit_code: Option<i32>, command: bool, turn_ended: bool) -> Self {
        let state = text(frame, "state").unwrap_or_default();
        if let Some(code) = exit_code.filter(|code| *code != 0) {
            return Self::Failed(format!("exit {code}"));
        }
        if state == "STATE_ERROR" || non_blank(frame, "error_message").is_some() {
            return Self::Failed("failed".into());
        }
        match state {
            "STATE_DONE" if command && exit_code.is_none() => Self::Finished,
            "STATE_DONE" => Self::Completed,
            _ if turn_ended => Self::NoResult,
            _ => Self::Running,
        }
    }

    fn render(&self) -> Html {
        let done = |kind: Option<&'static str>, glyph: Option<&'static str>, label: &str| {
            html! {
                <span class={classes!("codex-cmd-status", "done", kind)}>
                    if let Some(glyph) = glyph {
                        <span class="codex-cmd-glyph">{ glyph }</span>
                    }
                    { label.to_owned() }
                </span>
            }
        };
        match self {
            Self::Running => html! {
                <span class="codex-cmd-status running">
                    { "running" }<span class="codex-running-dots"></span>
                </span>
            },
            Self::Completed => done(Some("ok"), Some("\u{2713}"), "completed"),
            Self::Finished => done(None, None, "finished"),
            Self::Failed(label) => done(Some("err"), Some("\u{2717}"), label),
            Self::NoResult => done(None, None, "no result"),
        }
    }
}

/// `ListDirectory` → `List directory`.
fn tool_label(kind: &str) -> String {
    let mut label = String::with_capacity(kind.len() + 4);
    for (index, c) in kind.chars().enumerate() {
        if index > 0 && c.is_ascii_uppercase() {
            label.push(' ');
            label.push(c.to_ascii_lowercase());
        } else {
            label.push(c);
        }
    }
    label
}

fn tool_icon(kind: &str) -> &'static str {
    match kind {
        "RunCommand" => "$",
        "ViewFile" => "\u{1f4d6}",
        "EditFile" | "CreateFile" => "\u{270f}\u{fe0f}",
        "ListDirectory" => "\u{1f4c1}",
        "SearchDirectory" | "FindFile" | "SearchWeb" => "\u{1f50d}",
        "ReadUrlContent" => "\u{1f310}",
        "McpTool" => "\u{1f50c}",
        _ => "\u{26a1}",
    }
}

/// One tool call as a compact card: icon, name, a short argument summary and
/// its status on one line, with the full arguments and output folded under it.
/// A failure stays readable while the card is collapsed.
fn render_tool_card(frame: &Value, turn_ended: bool) -> (Option<&'static str>, Html) {
    let step = parse_step_details(frame).unwrap_or_default();
    let kind = step
        .tool()
        .or_else(|| text(frame, "step_kind").filter(|kind| is_tool_kind(kind)))
        .unwrap_or("Tool");
    let command = step
        .command
        .filter(|command| command.command_line.is_some());
    let status = ToolStatus::of(
        frame,
        command.as_ref().and_then(|command| command.exit_code),
        command.is_some(),
        turn_ended,
    );
    let description = non_blank(frame, "text");
    let summary = command
        .as_ref()
        .and_then(|command| command.command_line.clone())
        .or_else(|| {
            step.action.as_deref().map(|action| {
                action
                    .split_once(": ")
                    .map_or(action, |(_, value)| value)
                    .to_owned()
            })
        })
        .or_else(|| description.map(str::to_owned));
    let error = non_blank(frame, "error_message");
    let failed = matches!(status, ToolStatus::Failed(_));
    let action = match (&status, kind) {
        (ToolStatus::Completed, "ViewFile" | "ListDirectory" | "ReadUrlContent") => Some("read"),
        (ToolStatus::Completed, "SearchDirectory" | "FindFile" | "SearchWeb") => Some("search"),
        (ToolStatus::Completed, "EditFile" | "CreateFile") => Some("edit"),
        _ => None,
    };
    (
        action,
        html! {
            <div class={classes!("tool-use", "antigravity-tool", failed.then_some("failed"))}>
                <details class="antigravity-tool-details">
                    <summary class="tool-use-header">
                        <span class="tool-icon">{ tool_icon(kind) }</span>
                        <span class="tool-name">{ tool_label(kind) }</span>
                        if let Some(summary) = summary.as_deref() {
                            <code class="antigravity-tool-summary">{ summary }</code>
                        }
                        <span class="tool-header-spacer"></span>
                        <span class="tool-meta">{ status.render() }</span>
                    </summary>
                    <div class="antigravity-tool-body">
                        if let Some(description) = description.filter(|d| Some(*d) != summary.as_deref()) {
                            <div class="antigravity-tool-description">{ description }</div>
                        }
                        if let Some(command) = command {
                            <crate::components::renderers::tools::CommandResultCard
                                command={AttrValue::from(command.command_line.unwrap_or_default())}
                                output={command.combined_output.map(AttrValue::from)}
                                exit_code={command.exit_code.map(i64::from)}
                            />
                        } else if let Some(arguments) = step.arguments {
                            <crate::components::expandable::ExpandableText
                                full_text={arguments}
                                max_len={crate::components::expandable::limits::TOOL_OUTPUT}
                                tag="pre"
                                class={classes!("tool-input-content")}
                            />
                        }
                    </div>
                </details>
                if let Some(error) = error {
                    <div class="antigravity-tool-error">{ crate::components::markdown::linkify_urls(error) }</div>
                }
            </div>
        },
    )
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
    fn command_snapshots_preserve_scrollback_and_keep_the_latest_state() {
        let command = r#"{"type":"antigravity_event","event":"step_update","step_kind":"RunCommand","trajectory_id":"t","step_index":7,"update":{"command":"watch"}} "#;
        let mut rows = vec![super::super::super::RenderedMessage::new(
            "earlier reply".into(),
            None,
        )];
        for _ in 0..300 {
            push_tool_snapshot(
                &mut rows,
                super::super::super::RenderedMessage::new(command.into(), None),
            );
        }
        let done = command.replace(r#""command":"watch""#, r#""exitCode":0"#);
        push_tool_snapshot(
            &mut rows,
            super::super::super::RenderedMessage::new(done, None),
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].content(), "earlier reply");
        let frame: Value = serde_json::from_str(rows[1].content()).unwrap();
        assert_eq!(frame["update"]["command"], "watch");
        assert_eq!(frame["update"]["exitCode"], 0);
        let mut counts = shared::render_budget::render_window_counter();
        assert!(counts(command));
        assert!(!counts(command));
        assert!(counts("turn boundary"));
        assert!(counts(command));
        assert!(counts(&command.replace("7", "8")));
    }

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
            coalesce_steps([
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

    /// A tool step arrives once per state change; only its latest state shows.
    #[test]
    fn tool_steps_keep_one_snapshot_at_their_latest_state() {
        let search = |step: u64, state: &str, query: &str| {
            serde_json::json!({
                "type": "antigravity_event",
                "event": "step_update",
                "step_kind": "SearchDirectory",
                "source": "SOURCE_MODEL",
                "target": "TARGET_ENVIRONMENT",
                "trajectory_id": "main",
                "step_index": step,
                "state": state,
                "text": format!("Search for {query}"),
                "update": { "searchDirectory": { "query": query } },
            })
        };
        let done_a = search(7, "STATE_DONE", "binocle");
        let done_b = search(8, "STATE_DONE", "bionicle|ECIQuaternion");
        let frames = [
            search(7, "STATE_ACTIVE", "binocle"),
            search(7, "STATE_ACTIVE", "binocle"),
            done_a.clone(),
            search(8, "STATE_ACTIVE", "bionicle|ECIQuaternion"),
            search(8, "STATE_ACTIVE", "bionicle|ECIQuaternion"),
            search(8, "STATE_ACTIVE", "bionicle|ECIQuaternion"),
            done_b.clone(),
        ];
        assert_eq!(coalesce_steps(frames.clone()), vec![done_a, done_b]);
        // The two distinct completed searches share one expandable row.
        assert_eq!(render_antigravity_turn_parts(frames, Uuid::nil()).len(), 1);
    }

    /// A state-only DONE reclassifies as `Message` and carries no payload or
    /// text; it must not erase what the ACTIVE snapshot showed.
    #[test]
    fn sparse_done_snapshot_keeps_the_earlier_payload() {
        let active = serde_json::json!({
            "type": "antigravity_event",
            "event": "step_update",
            "step_kind": "SearchDirectory",
            "trajectory_id": "main",
            "step_index": 7,
            "state": "STATE_ACTIVE",
            "is_final": false,
            "text": "Search .github for binocle",
            "update": { "searchDirectory": { "query": "binocle" } },
        });
        let sparse_done = serde_json::json!({
            "type": "antigravity_event",
            "event": "step_update",
            "step_kind": "Message",
            "trajectory_id": "main",
            "step_index": 7,
            "state": "STATE_DONE",
            "is_final": true,
            "text": "",
            "error_message": null,
            "update": { "state": "STATE_DONE" },
        });
        let merged = coalesce_steps([active, sparse_done]);
        assert_eq!(merged.len(), 1);
        let step = &merged[0];
        assert_eq!(text(step, "step_kind"), Some("SearchDirectory"));
        assert_eq!(text(step, "state"), Some("STATE_DONE"));
        assert_eq!(step["is_final"], true);
        assert_eq!(text(step, "text"), Some("Search .github for binocle"));
        assert_eq!(
            parse_step_details(step)
                .and_then(|step| step.action)
                .as_deref(),
            Some("search: binocle")
        );
    }

    /// A blank later snapshot of a reply keeps the visible text.
    #[test]
    fn blank_reply_snapshot_keeps_the_visible_text() {
        let reply = |text: &str| {
            serde_json::json!({
                "type": "antigravity_event", "event": "step_update",
                "step_kind": "Message", "source": "SOURCE_MODEL", "target": "TARGET_USER",
                "trajectory_id": "main", "step_index": 5, "text": text,
            })
        };
        let merged = coalesce_steps([reply("Morning!"), reply("")]);
        assert_eq!(merged, vec![reply("Morning!")]);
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
            render_antigravity_turn_parts(
                [step, trajectory, terminal.clone(), terminal],
                Uuid::nil()
            )
            .len(),
            2,
            "each failed turn gets one notice"
        );
    }

    /// The shapes a Gemini 429 arrives in: the step copy Go-quoted with `\n`
    /// escapes, the trajectory copy with real newlines, both ending in Go's
    /// `Details: [map[…]]` dump.
    #[test]
    fn quoted_and_plain_copies_of_a_provider_error_fold_into_one_readable_detail() {
        let message = "Error 429, Message: You exceeded your current quota.\n\
                       * Quota exceeded for metric: requests, limit: 0\n\
                       Please retry in 11h4m37s., Status: RESOURCE_EXHAUSTED";
        let dump =
            ", Details: [map[@type:type.googleapis.com/google.rpc.RetryInfo retryDelay:39877s]]";
        let quoted = format!("{message}{dump}").replace('\n', "\\n");
        let step = serde_json::json!({
            "type": "antigravity_event",
            "event": "step_update",
            "step_kind": "Error",
            "text": format!("Agent execution terminated due to error. (\"agent executor error: {quoted}\")"),
            "error_message": "Agent execution terminated due to error."
        });
        let trajectory = serde_json::json!({
            "type": "antigravity_event",
            "event": "trajectory_state_update",
            "error_code": "RESOURCE_EXHAUSTED",
            "error": format!("{message}{dump}")
        });

        let mut failure = TurnFailure::default();
        failure.record(diagnostic(&step).unwrap());
        failure.record(diagnostic(&trajectory).unwrap());
        assert_eq!(failure.details, [message]);
    }

    #[test]
    fn details_tail_is_cut_only_from_a_structured_provider_error() {
        let dump =
            ", Details: [map[@type:type.googleapis.com/google.rpc.RetryInfo retryDelay:39877s]]";
        assert_eq!(
            strip_go_details(&format!("Error 429, Message: quota, Status: X{dump}")),
            "Error 429, Message: quota, Status: X"
        );
        for kept in [
            "Error reading config, Details: [map[a:b]]".to_string(),
            format!("tool failed{dump}"),
            "Error 500, Message: see Details: [map[x]] above".to_string(),
        ] {
            assert_eq!(strip_go_details(&kept), kept);
        }
    }

    #[test]
    fn go_unquoting_keeps_unknown_escapes() {
        assert_eq!(
            unescape_go_quoted(r#"a\nb \"c\" \\ \x"#),
            "a\nb \"c\" \\ \\x"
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
            render_antigravity_turn_parts(std::iter::repeat_n(step, 4), Uuid::nil()).len(),
            1
        );
    }

    #[test]
    fn system_task_output_is_model_input_and_leaves_the_command_card_visible() {
        let mut notice = serde_json::json!({
            "type": "antigravity_event", "event": "step_update",
            "step_kind": "Message", "source": "SOURCE_SYSTEM",
            "target": "TARGET_MODEL", "state": "STATE_DONE",
            "text": "[Message] sender=session/task-419 The command exited with code 101."
        });
        let command = serde_json::json!({
            "type": "antigravity_event", "event": "step_update", "step_kind": "RunCommand",
            "update": {"runCommand": {"commandLine": "cargo check"}}
        });
        assert!(render_antigravity_frame_content(&notice, Uuid::nil()).is_none());
        assert_eq!(
            render_antigravity_turn_parts([notice.clone(), command], Uuid::nil()).len(),
            1
        );
        notice["target"] = serde_json::json!("TARGET_USER");
        assert!(render_antigravity_frame_content(&notice, Uuid::nil()).is_some());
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
        assert!(render_antigravity_frame_content(&message, Uuid::nil()).is_none());
        message["source"] = serde_json::json!("SOURCE_MODEL");
        assert!(!is_model_input_message(&message));

        let mut state = serde_json::json!({
            "type": "antigravity_event",
            "event": "trajectory_state_update",
            "state": "STATE_RUNNING"
        });
        assert!(render_antigravity_frame_content(&state, Uuid::nil()).is_none());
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
                parse_step_details(&serde_json::from_str(wire).unwrap())
                    .and_then(|step| step.action)
                    .as_deref(),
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
