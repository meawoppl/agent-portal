//! Cross-agent activity classification of transcript frames.

use crate::components::codex_renderer::exec_view::{FileUpdateChange, ThreadItem};
use crate::components::message_renderer::types::ClaudeMessage;
use crate::components::message_renderer::RenderedMessage;
use crate::pages::dashboard::types::PendingPermission;
use std::collections::HashSet;

/// Cross-agent activity classification used by the session-rail sparkline and
/// the pending-send reconciler. The same enum bridges Claude wire shapes
/// (`ClaudeOutput::Assistant` / `User` / etc.) and Codex `CodexEvent` shapes
/// — so a Codex agent reply lights up the rail in `assistant` color just like
/// a Claude assistant reply does, instead of falling through to `Unknown` and
/// rendering as a gray "other" smear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ActivityTag {
    /// Agent reply (Claude `assistant`, Codex `item.{started,updated,completed}`
    /// carrying agent / reasoning / tool-use items).
    Assistant,
    /// User input echo (Claude `user`).
    User,
    /// File-read style tool output. Uses the same green tick as Claude's
    /// user-shaped read tool-result envelope without participating in
    /// pending-send reconciliation as a real user echo.
    Read,
    /// End-of-turn result/summary (Claude `result`, Codex `turn.completed`).
    Result,
    /// Portal frame (connect/disconnect/reconnect notices, raw frame
    /// attachments). Protocol-agnostic.
    Portal,
    /// Error envelope or turn failure.
    Error,
    /// System-level message that doesn't fit elsewhere — renders as the
    /// neutral `tick-other` gray.
    System,
    /// Anthropic rate-limit event — neutral.
    RateLimit,
    /// Parse failure or completely unrecognized wire shape — neutral.
    Unknown,
    /// Bookkeeping frame with no user-visible content — no tick (keeps
    /// the rail readable). Distinct from `Unknown` which renders as gray
    /// `tick-other`; suppressed frames are invisible.
    Suppressed,
    /// Start of a compaction range (sparkline range marker).
    CompactionStart,
    /// End of a compaction range.
    CompactionEnd,
    /// Start of a sub-task range.
    TaskStart,
    /// End of a sub-task range.
    TaskEnd,
}

/// Enrich Codex FileChange permission requests with filenames resolved from
/// the already-streamed item events. The Codex approval request carries only
/// `itemId`, while the matching `item.started` / patch-updated frames carry
/// the human-readable paths and diffs.
pub(crate) fn enrich_codex_file_change_permission(
    mut perm: PendingPermission,
    messages: &[RenderedMessage],
) -> PendingPermission {
    let Ok(shared::CodexPermissionInput::FileChange {
        item_id,
        paths,
        reason,
        grant_root,
    }) = serde_json::from_value::<shared::CodexPermissionInput>(perm.input.clone())
    else {
        return perm;
    };

    if !paths.is_empty() {
        return perm;
    }

    let resolved_paths = codex_file_change_paths_for_item(messages, &item_id);
    if resolved_paths.is_empty() {
        return perm;
    }

    let enriched = shared::CodexPermissionInput::FileChange {
        item_id,
        paths: resolved_paths,
        reason,
        grant_root,
    };
    if let Ok(input) = serde_json::to_value(enriched) {
        perm.input = input;
    }
    perm
}

fn codex_file_change_paths_for_item(messages: &[RenderedMessage], item_id: &str) -> Vec<String> {
    use crate::components::codex_renderer::{CodexEvent, CodexItem};

    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for message in messages {
        let Ok(event) = serde_json::from_str::<CodexEvent>(message.content()) else {
            continue;
        };
        match event {
            CodexEvent::ItemStarted {
                item:
                    Some(
                        CodexItem::Thread(ThreadItem::FileChange(file_change))
                        | CodexItem::ThreadWithMetadata {
                            item: ThreadItem::FileChange(file_change),
                            ..
                        },
                    ),
            }
            | CodexEvent::ItemUpdated {
                item:
                    Some(
                        CodexItem::Thread(ThreadItem::FileChange(file_change))
                        | CodexItem::ThreadWithMetadata {
                            item: ThreadItem::FileChange(file_change),
                            ..
                        },
                    ),
            }
            | CodexEvent::ItemCompleted {
                item:
                    Some(
                        CodexItem::Thread(ThreadItem::FileChange(file_change))
                        | CodexItem::ThreadWithMetadata {
                            item: ThreadItem::FileChange(file_change),
                            ..
                        },
                    ),
            } if file_change.id == item_id => {
                push_file_change_paths(&mut paths, &mut seen, &file_change.changes);
            }
            CodexEvent::FileChangePatchUpdated {
                params: Some(params),
            } if params.item_id.as_deref() == Some(item_id) => {
                if let Some(changes) = params.changes {
                    push_file_change_paths(&mut paths, &mut seen, &changes);
                }
            }
            _ => {}
        }
    }
    paths
}

fn push_file_change_paths(
    paths: &mut Vec<String>,
    seen: &mut HashSet<String>,
    changes: &[FileUpdateChange],
) {
    for change in changes {
        if seen.insert(change.path.clone()) {
            paths.push(change.path.clone());
        }
    }
}

impl ActivityTag {
    #[cfg(test)]
    const ALL: [Self; 14] = [
        Self::Assistant,
        Self::User,
        Self::Read,
        Self::Result,
        Self::Portal,
        Self::Error,
        Self::System,
        Self::RateLimit,
        Self::Unknown,
        Self::Suppressed,
        Self::CompactionStart,
        Self::CompactionEnd,
        Self::TaskStart,
        Self::TaskEnd,
    ];

    /// CSS class suffix for the sparkline tick — `format!("tick-{}", suffix)`
    /// matches `frontend/styles/session-rail.css:.sparkline-tick.tick-*`.
    /// Returns `None` for range markers (compaction / task), which are
    /// rendered as `.sparkline-range` rather than as point ticks.
    pub fn tick_css(self) -> Option<&'static str> {
        match self {
            Self::Assistant => Some("assistant"),
            Self::User | Self::Read => Some("user"),
            Self::Result => Some("result"),
            Self::Portal => Some("portal"),
            Self::Error => Some("error"),
            Self::System | Self::RateLimit | Self::Unknown => Some("other"),
            Self::Suppressed
            | Self::CompactionStart
            | Self::CompactionEnd
            | Self::TaskStart
            | Self::TaskEnd => None,
        }
    }

    /// Range markers don't render as ticks. Used by the sparkline tick-iteration
    /// to skip them in one pass.
    pub fn is_range_marker(self) -> bool {
        matches!(
            self,
            Self::CompactionStart | Self::CompactionEnd | Self::TaskStart | Self::TaskEnd
        )
    }

    /// CSS suffix for range markers. Kept beside [`Self::tick_css`] so the
    /// renderer and stylesheet contract has one typed mapping.
    pub fn range_css(self) -> Option<&'static str> {
        match self {
            Self::CompactionStart | Self::CompactionEnd => Some("compaction"),
            Self::TaskStart | Self::TaskEnd => Some("task"),
            Self::Assistant
            | Self::User
            | Self::Read
            | Self::Result
            | Self::Portal
            | Self::Error
            | Self::System
            | Self::RateLimit
            | Self::Unknown
            | Self::Suppressed => None,
        }
    }

    /// Bookkeeping frames are suppressed — never rendered as ticks.
    pub fn is_suppressed(self) -> bool {
        matches!(self, Self::Suppressed)
    }

    pub fn is_compaction_start(self) -> bool {
        matches!(self, Self::CompactionStart)
    }
    pub fn is_compaction_end(self) -> bool {
        matches!(self, Self::CompactionEnd)
    }
    pub fn is_task_start(self) -> bool {
        matches!(self, Self::TaskStart)
    }
    pub fn is_task_end(self) -> bool {
        matches!(self, Self::TaskEnd)
    }
}

/// Wire `type` tag for a typed [`ClaudeMessage`] variant, expressed as an
/// [`ActivityTag`]. Total: every parseable Claude shape maps to a real tag
/// (unparseable frames never construct a `ClaudeMessage` since #1675).
pub(crate) fn message_type_tag(m: &ClaudeMessage) -> ActivityTag {
    match m {
        ClaudeMessage::System(_) => ActivityTag::System,
        ClaudeMessage::Assistant(_) => ActivityTag::Assistant,
        ClaudeMessage::Result(result) if result.is_error => ActivityTag::Error,
        ClaudeMessage::Result(_) => ActivityTag::Result,
        ClaudeMessage::User(_) | ClaudeMessage::OptimisticUser(_) => ActivityTag::User,
        ClaudeMessage::Error(_) => ActivityTag::Error,
        ClaudeMessage::Portal(_) => ActivityTag::Portal,
        ClaudeMessage::RateLimitEvent(_) => ActivityTag::RateLimit,
        ClaudeMessage::CommandLifecycle(_) => ActivityTag::Suppressed,
        ClaudeMessage::ConversationReset(_) => ActivityTag::System,
        ClaudeMessage::LocalError(_) => ActivityTag::Error,
    }
}

/// Extract the user-text payload from a typed user message for pending-send
/// echo matching. Returns the top-level `content` string when present (used by
/// the frontend's optimistic-send synthesizer and the codex shim's synthesized
/// echo) and otherwise concatenates `ContentBlock::Text` blocks from
/// `message.content` (the shape Claude's `--replay-user-messages` emits).
pub(crate) fn extract_user_text(m: &ClaudeMessage) -> Option<String> {
    let ClaudeMessage::User(u) = m else {
        if let ClaudeMessage::OptimisticUser(u) = m {
            return Some(u.content.clone());
        }
        return None;
    };
    let blocks = &u.message.content;
    let texts: Vec<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            crate::components::message_renderer::claude_view::ContentBlock::Text(t) => {
                Some(t.text.as_str())
            }
            _ => None,
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join(""))
    }
}

/// Compute the next `should_autoscroll` value when the scroll listener
/// reports a new at-bottom reading. Returns `None` when no transition has
/// occurred (caller should skip the re-render) and `Some(new_value)` when
/// the flag flips. The transition gate lives here, outside the component,
/// so it can be unit-tested without a Yew `Context`.
pub(crate) fn autoscroll_transition(current: bool, new_at_bottom: bool) -> Option<bool> {
    if current == new_at_bottom {
        None
    } else {
        Some(new_at_bottom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnActivity {
    Working,
    AwaitingInput,
}

pub(super) fn latest_turn_activity(
    messages: impl DoubleEndedIterator<Item = impl AsRef<str>>,
    agent_type: shared::AgentType,
) -> Option<TurnActivity> {
    use crate::components::agent_frame::{AgentFrameKind, AgentFrameRegistry};

    for msg in messages.rev() {
        let frame = AgentFrameRegistry::parse(msg.as_ref(), agent_type);
        let kind = frame.kind();
        if kind.is_terminator() {
            return Some(TurnActivity::AwaitingInput);
        }
        if matches!(
            kind,
            AgentFrameKind::ClaudeAssistant
                | AgentFrameKind::ClaudeUser
                | AgentFrameKind::OptimisticUser
                | AgentFrameKind::CodexThreadStarted
                | AgentFrameKind::CodexTurnStarted
                | AgentFrameKind::CodexItemStarted
                | AgentFrameKind::CodexItemUpdated
                | AgentFrameKind::CodexItemCompleted
                | AgentFrameKind::MuseRecord
                | AgentFrameKind::AntigravityEvent
        ) {
            return Some(TurnActivity::Working);
        }
    }
    None
}
/// Parse a server ISO timestamp to epoch-ms, treating a timezone-less string
/// as UTC.
///
/// The backend serializes message `created_at` as a *naive* datetime (e.g.
/// `2026-05-17T12:34:56.789`, no offset — see `backend/handlers/messages.rs`).
/// `js_sys::Date::parse` reads a date-time form without an offset as *local*
/// time, so on a browser west of UTC the event lands hours in the future
/// relative to `js_sys::Date::now()`. That pushed sparkline ticks far past the
/// 100% right edge (`left: ~8000%`) — invisibly off the pill. Appending `Z`
/// when the string carries no timezone pins it to UTC so it lines up with
/// `Date::now()`. Returns `NaN` when unparseable (callers check `is_finite`).
pub(crate) fn parse_iso_ms_utc(iso: &str) -> f64 {
    js_sys::Date::parse(&shared::time::normalize_iso_utc(iso))
}

/// Derive the [`ActivityTag`] used by `on_activity` from a
/// raw wire JSON string. Centralizes the parse-and-classify dance previously
/// duplicated between `LoadHistory` (REST replay) and `handle_received_output`
/// (live wire) so a classification change lands in one place.
///
/// Tries `shared::ClaudeOutput` first (the typed Claude wire shape, where
/// system messages disambiguate into the four sparkline range-marker tags),
/// then falls back to the local lenient `ClaudeMessage`. If both fail, tries
/// `CodexEvent`, `muse_record`, and Antigravity preview shapes, mapping each into a
/// shared [`ActivityTag`] so non-Claude sessions get colored sparklines
/// with the same palette as Claude (assistant=blue, result=orange, error=red).
/// Returns [`ActivityTag::Unknown`] when nothing parses.
pub(crate) fn classify_output_msg_type(output: &str) -> ActivityTag {
    if let Ok(claude_msg) = serde_json::from_str::<shared::ClaudeOutput>(output) {
        let mut tag = match claude_msg.message_type().as_str() {
            "assistant" => ActivityTag::Assistant,
            "user" => ActivityTag::User,
            "result" if matches!(&claude_msg, shared::ClaudeOutput::Result(result) if result.is_error) => {
                ActivityTag::Error
            }
            "result" => ActivityTag::Result,
            "portal" => ActivityTag::Portal,
            "error" => ActivityTag::Error,
            "system" => ActivityTag::System,
            "rate_limit_event" => ActivityTag::RateLimit,
            _ => ActivityTag::Unknown,
        };
        if let shared::ClaudeOutput::System(sys) = &claude_msg {
            if let Some(status) = sys.as_status() {
                if status.status.as_ref().map(|s| s.as_str()) == Some("compacting") {
                    tag = ActivityTag::CompactionStart;
                }
            } else if shared::is_compaction_boundary(sys) {
                tag = ActivityTag::CompactionEnd;
            } else if sys.as_task_started().is_some() {
                tag = ActivityTag::TaskStart;
            } else if sys.as_task_notification().is_some() {
                tag = ActivityTag::TaskEnd;
            }
        }
        return tag;
    }
    if let Ok(parsed) = ClaudeMessage::parse(output) {
        // Portal-local and Codex errors share {type: error, message}. Match
        // the renderer registry's Codex precedence so willRetry survives the
        // lenient local-error fallback instead of becoming a terminal error.
        if matches!(parsed, ClaudeMessage::LocalError(_)) {
            if let Some(tag) = classify_codex_event(output) {
                return tag;
            }
        }
        return message_type_tag(&parsed);
    }
    if let Some(tag) = classify_codex_event(output) {
        return tag;
    }
    if let Some(tag) = classify_muse_event(output) {
        return tag;
    }
    if let Some(tag) = classify_antigravity_event(output) {
        return tag;
    }
    ActivityTag::Unknown
}

fn classify_antigravity_event(output: &str) -> Option<ActivityTag> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("antigravity_turn_completed") => {
            if value
                .get("is_error")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                Some(ActivityTag::Error)
            } else {
                Some(ActivityTag::Result)
            }
        }
        Some("antigravity_event") => match value.get("event").and_then(serde_json::Value::as_str) {
            Some("trajectory_state_update")
                if value
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|state| {
                        state.contains("ERROR") || state.contains("CANCELLED")
                    }) =>
            {
                Some(ActivityTag::Error)
            }
            Some("step_update")
                if value
                    .get("error_message")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|message| !message.is_empty()) =>
            {
                Some(ActivityTag::Error)
            }
            Some("step_update" | "trajectory_state_update") => Some(ActivityTag::Assistant),
            _ => Some(ActivityTag::Suppressed),
        },
        _ => None,
    }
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

/// Map a Muse journal record to a cross-agent [`ActivityTag`] so the
/// sparkline lights up on Muse sessions the same way it does on Claude/Codex.
/// Muse emits ~100 `muse_record` JSON lines per turn; the reducer already
/// groups them into one task-tree card, but the sparkline still ticks per
/// record, so each record gets a color that reuses Claude's palette:
/// - `task.stream.linked` / `task.lifecycle.*` (proposed/accepted/scheduled/
///   started/status/output/side_effect_intent) → `Assistant` (blue, agent working)
/// - `task.lifecycle.*` terminal failed/rejected/cancelled → `Error` (red)
/// - `task.lifecycle.completed` → `Assistant` (work finished but not turn-end)
/// - `tool.result` success → `Assistant`, failure → `Error`
/// - `run.terminal.completed` (carries the final markdown answer) → `Result`
///   (orange, turn ended — same as Claude `result` / Codex `turn.completed`)
/// - `run.terminal.*` non-completed → `Error`
/// - other bookkeeping (`run.model.configured`, `command.received`, etc.)
///   → `Suppressed` (no tick, keeps the rail readable) — distinct from
///   returning `None` which would fall through to `Unknown` gray
fn classify_muse_event(output: &str) -> Option<ActivityTag> {
    let env = serde_json::from_str::<MuseActivityEnvelope>(output).ok()?;
    if env.kind != "muse_record" {
        return None;
    }
    let payload_type = env.payload_type;
    let typed = muse_codes::MusePayload::from_parts(&payload_type, env.payload).ok()?;
    match typed {
        muse_codes::MusePayload::TaskStreamLinked(_) => Some(ActivityTag::Assistant),
        muse_codes::MusePayload::TaskLifecycle(lc) => match lc.event {
            muse_codes::TaskLifecycleEvent::Failed { .. }
            | muse_codes::TaskLifecycleEvent::Rejected { .. }
            | muse_codes::TaskLifecycleEvent::Cancelled { .. } => Some(ActivityTag::Error),
            // `completed` is a task terminal but not a turn terminal — keep
            // it as assistant-blue so the rail doesn't strobe orange on
            // every tool-task; the turn's `run.terminal.completed` provides
            // the single orange tick.
            muse_codes::TaskLifecycleEvent::Completed { .. } => Some(ActivityTag::Assistant),
            _ => Some(ActivityTag::Assistant),
        },
        muse_codes::MusePayload::ToolResult(tr) => match tr.outcome() {
            Some("failure") => Some(ActivityTag::Error),
            _ => Some(ActivityTag::Assistant),
        },
        muse_codes::MusePayload::RunTerminal(rt) => {
            if rt.terminal == "completed" {
                Some(ActivityTag::Result)
            } else {
                Some(ActivityTag::Error)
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
        | muse_codes::MusePayload::Unknown { .. } => Some(ActivityTag::Suppressed),
    }
}

/// Map a Codex wire frame to a cross-agent [`ActivityTag`] so the sparkline
/// lights up on Codex sessions the same way it does on Claude. Returns `None`
/// for thread/turn-started signals and streaming deltas (those don't render
/// visible cards, so the sparkline stays clean) and for unparseable JSON.
fn classify_codex_event(output: &str) -> Option<ActivityTag> {
    use crate::components::codex_renderer::app_view::ThreadItemPayload as AppServerThreadItem;
    use crate::components::codex_renderer::exec_view::ThreadItem;
    use crate::components::codex_renderer::{CodexEvent, CodexItem};
    let event: CodexEvent = serde_json::from_str(output).ok()?;
    match event {
        CodexEvent::ItemStarted { item: Some(item) }
        | CodexEvent::ItemUpdated { item: Some(item) }
        | CodexEvent::ItemCompleted { item: Some(item) } => match item {
            CodexItem::Other(_) => Some(ActivityTag::Assistant),
            CodexItem::AppServer(item) => match &item.payload {
                AppServerThreadItem::ContextCompaction { .. }
                | AppServerThreadItem::CollabAgentToolCall { .. } => Some(ActivityTag::Assistant),
                AppServerThreadItem::UserMessage { .. } => Some(ActivityTag::Suppressed),
                // Every app-server item now has either a specialized card or
                // a bounded diagnostic fallback, so visible work gets a tick.
                _ => Some(ActivityTag::Assistant),
            },
            CodexItem::Thread(item) | CodexItem::ThreadWithMetadata { item, .. } => match item {
                ThreadItem::Error(_) => Some(ActivityTag::Error),
                ThreadItem::CommandExecution(ref it)
                    if command_execution_reads_file(&it.command) =>
                {
                    Some(ActivityTag::Read)
                }
                ThreadItem::AgentMessage(_)
                | ThreadItem::Reasoning(_)
                | ThreadItem::CommandExecution(_)
                | ThreadItem::FileChange(_)
                | ThreadItem::McpToolCall(_)
                | ThreadItem::WebSearch(_)
                | ThreadItem::TodoList(_)
                | ThreadItem::UserMessage(_) => Some(ActivityTag::Assistant),
            },
        },
        CodexEvent::TurnFailed { .. } => Some(ActivityTag::Error),
        CodexEvent::TurnCompleted {
            status: Some(status),
            ..
        } if status != "completed" => Some(ActivityTag::Error),
        CodexEvent::TurnCompleted { .. } => Some(ActivityTag::Result),
        // Retry and hook diagnostics are notices, not turn terminators.
        // Error drives edit-stack failure and stops Send all in SessionView.
        CodexEvent::Error { error } if error.will_retry => Some(ActivityTag::System),
        CodexEvent::HookCompleted { .. } => Some(ActivityTag::System),
        CodexEvent::Error { .. } => Some(ActivityTag::Error),
        // `thread.started` / `turn.started` and the streaming deltas
        // (PlanDelta / ReasoningTextDelta / ReasoningSummaryPartAdded) and the
        // diff/plan/patch updates don't render visible per-event cards (the
        // consolidated content lands in `item.completed` / `turn/plan/updated`),
        // so emit no sparkline tick.
        _ => None,
    }
}

fn command_execution_reads_file(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return false;
    }

    let normalized = command.replace("\\\"", "\"");
    is_numbered_line_read(&normalized) || is_sed_print_read(&normalized)
}

fn is_numbered_line_read(command: &str) -> bool {
    command.contains("nl -ba ") && command.contains("| sed -n ")
}

fn is_sed_print_read(command: &str) -> bool {
    if command.contains("sed -i") || !command.contains("sed -n ") {
        return false;
    }

    command.contains('p')
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- autoscroll_transition ---

    #[test]
    fn autoscroll_transition_returns_none_when_unchanged() {
        assert_eq!(autoscroll_transition(true, true), None);
        assert_eq!(autoscroll_transition(false, false), None);
    }

    #[test]
    fn autoscroll_transition_disables_when_user_scrolls_up() {
        // User was tailing, scrolled away from bottom -> tailing turns off
        // and the jump-to-live pill should render.
        assert_eq!(autoscroll_transition(true, false), Some(false));
    }

    #[test]
    fn autoscroll_transition_re_enables_when_user_scrolls_back_to_bottom() {
        // User had scrolled up, now scrolled back to bottom -> tailing
        // resumes and the jump-to-live pill should disappear.
        assert_eq!(autoscroll_transition(false, true), Some(true));
    }

    // --- ActivityTag ---

    #[test]
    fn activity_tag_tick_css_matches_existing_css_classes() {
        // The string suffixes here must match `.sparkline-tick.tick-*` rules
        // in `frontend/styles/session-rail.css`. If a rename happens, this
        // test pins both sides.
        assert_eq!(ActivityTag::Assistant.tick_css(), Some("assistant"));
        assert_eq!(ActivityTag::User.tick_css(), Some("user"));
        assert_eq!(ActivityTag::Read.tick_css(), Some("user"));
        assert_eq!(ActivityTag::Result.tick_css(), Some("result"));
        assert_eq!(ActivityTag::Portal.tick_css(), Some("portal"));
        assert_eq!(ActivityTag::Error.tick_css(), Some("error"));
        assert_eq!(ActivityTag::System.tick_css(), Some("other"));
        assert_eq!(ActivityTag::RateLimit.tick_css(), Some("other"));
        assert_eq!(ActivityTag::Unknown.tick_css(), Some("other"));
        assert_eq!(ActivityTag::CompactionStart.tick_css(), None);
        assert_eq!(ActivityTag::CompactionEnd.tick_css(), None);
        assert_eq!(ActivityTag::TaskStart.tick_css(), None);
        assert_eq!(ActivityTag::TaskEnd.tick_css(), None);
    }

    #[test]
    fn activity_tag_tick_css_matches_css_file() {
        const CSS: &str = include_str!("../../../../../styles/session-rail.css");
        for tag in ActivityTag::ALL {
            if let Some(suffix) = tag.tick_css() {
                let selector = format!(".sparkline-tick.tick-{suffix}");
                assert!(CSS.contains(&selector), "missing CSS selector {selector}");
            }
            if let Some(suffix) = tag.range_css() {
                let selector = format!(".sparkline-range.tick-{suffix}");
                assert!(CSS.contains(&selector), "missing CSS selector {selector}");
            }
        }
    }

    #[test]
    fn activity_tag_range_marker_predicates() {
        assert!(ActivityTag::CompactionStart.is_range_marker());
        assert!(ActivityTag::CompactionEnd.is_range_marker());
        assert!(ActivityTag::TaskStart.is_range_marker());
        assert!(ActivityTag::TaskEnd.is_range_marker());
        assert!(!ActivityTag::Assistant.is_range_marker());
        assert!(!ActivityTag::Read.is_range_marker());
        assert!(!ActivityTag::Unknown.is_range_marker());

        assert!(ActivityTag::CompactionStart.is_compaction_start());
        assert!(ActivityTag::CompactionEnd.is_compaction_end());
        assert!(ActivityTag::TaskStart.is_task_start());
        assert!(ActivityTag::TaskEnd.is_task_end());
    }

    #[test]
    fn enrich_codex_file_change_permission_resolves_paths_from_item_events() {
        let messages = vec![
            RenderedMessage::new(
                r#"{"type":"item.started","item":{"type":"fileChange","id":"fc1","changes":[{"path":"src/main.rs","kind":{"type":"update"},"diff":"@@ -1 +1 @@"},{"path":"src/lib.rs","kind":{"type":"add"},"diff":"new"}],"status":"inProgress"}}"#
                    .to_string(),
                None,
            ),
            RenderedMessage::new(
                r#"{"type":"item/fileChange/patchUpdated","params":{"itemId":"fc1","changes":[{"path":"src/main.rs","kind":{"type":"update"},"diff":"@@ -1 +1 @@"},{"path":"tests/app.rs","kind":{"type":"delete"},"diff":"gone"}]}}"#
                    .to_string(),
                None,
            ),
        ];
        let perm = PendingPermission {
            request_id: "rid-1".to_string(),
            tool_name: "FileChange".to_string(),
            input: serde_json::json!({
                "tool": "fileChange",
                "itemId": "fc1"
            }),
            permission_suggestions: vec![],
        };

        let enriched = enrich_codex_file_change_permission(perm, &messages);
        let parsed: shared::CodexPermissionInput = serde_json::from_value(enriched.input).unwrap();

        assert_eq!(
            parsed,
            shared::CodexPermissionInput::FileChange {
                item_id: "fc1".to_string(),
                paths: vec![
                    "src/main.rs".to_string(),
                    "src/lib.rs".to_string(),
                    "tests/app.rs".to_string()
                ],
                reason: None,
                grant_root: None,
            }
        );
    }

    // --- classify_output_msg_type ---

    #[test]
    fn classify_output_msg_type_returns_unknown_for_garbage() {
        assert_eq!(classify_output_msg_type("not-json"), ActivityTag::Unknown);
        assert_eq!(classify_output_msg_type(""), ActivityTag::Unknown);
    }

    #[test]
    fn classify_output_msg_type_recognizes_assistant_envelope() {
        let json = r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[]},"session_id":"01890000-0000-7000-8000-000000000001"}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_output_msg_type_recognizes_user_envelope() {
        let json = r#"{"type":"user","content":"hi"}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::User);
    }

    #[test]
    fn classify_output_msg_type_recognizes_portal_envelope() {
        // Portal frames aren't part of `shared::ClaudeOutput` — the first
        // parse fails and the classifier falls through to the local lenient
        // `ClaudeMessage::Portal` shape via `message_type_tag`.
        let json = r#"{"type":"portal","content":[{"type":"text","text":"hi"}]}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Portal);
    }

    #[test]
    fn classify_output_msg_type_recognizes_error_envelope() {
        let json = r#"{"type":"error","error":{"type":"api_error","message":"boom"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Error);
    }

    // --- classify_codex_event: regression target for "gray ticks on Codex" ---

    #[test]
    fn classify_codex_item_completed_agent_message_is_assistant() {
        let json =
            r#"{"type":"item.completed","item":{"type":"agent_message","id":"i1","text":"hi"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_codex_item_started_command_execution_is_assistant() {
        // Tool-use lifecycle events count as "agent working" for sparkline
        // purposes — same color as the agent's text reply.
        let json = r#"{"type":"item.started","item":{"type":"command_execution","id":"c1","command":"echo hi","status":"in_progress"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_codex_numbered_file_read_command_is_read() {
        let json = r#"{"type":"item.completed","item":{"type":"command_execution","id":"c1","command":"/bin/bash -lc \"nl -ba claude-session-lib/src/proxy_session/output_forwarder.rs | sed -n '45,82p'\"","aggregated_output":"45\tlet max_bytes = max_image_mb;","exit_code":0,"status":"completed"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Read);
        assert_eq!(classify_output_msg_type(json).tick_css(), Some("user"));
    }

    #[test]
    fn classify_codex_sed_print_file_read_command_is_read() {
        let json = r#"{"type":"item.completed","item":{"type":"command_execution","id":"c1","command":"sed -n '1,40p' frontend/src/pages/dashboard/session_view/helpers.rs","aggregated_output":"//! Pure helpers","exit_code":0,"status":"completed"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Read);
    }

    #[test]
    fn classify_codex_non_read_command_execution_stays_assistant() {
        let json = r#"{"type":"item.completed","item":{"type":"command_execution","id":"c1","command":"cargo test -p frontend","aggregated_output":"ok","exit_code":0,"status":"completed"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_codex_item_completed_file_change_is_assistant() {
        // FileChange must carry a real `status` (PatchApplyStatus) for the
        // typed `ThreadItem` to deserialize — upstream's struct is strict
        // here. Pre-#827 the local mirror tolerated a missing status.
        let json = r#"{"type":"item.completed","item":{"type":"file_change","id":"f1","changes":[],"status":"completed"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_codex_item_completed_error_is_error() {
        let json =
            r#"{"type":"item.completed","item":{"type":"error","id":"e1","message":"boom"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Error);
    }

    #[test]
    fn new_app_server_cards_get_activity_ticks() {
        for item in [
            r#"{"type":"imageGeneration","id":"x","result":"","status":"completed"}"#,
            r#"{"type":"subAgentActivity","id":"x","agentPath":"/worker","agentThreadId":"t","kind":"started"}"#,
            r#"{"type":"dynamicToolCall","id":"x","tool":"lookup","arguments":{},"status":"completed"}"#,
            r#"{"type":"sleep","id":"x","durationMs":500}"#,
        ] {
            let wire = format!(r#"{{"type":"item.completed","item":{item}}}"#);
            assert_eq!(
                classify_codex_event(&wire),
                Some(ActivityTag::Assistant),
                "{wire}"
            );
        }
    }

    #[test]
    fn classify_codex_turn_completed_is_result() {
        // Turn-end summary mirrors Claude's `result` semantic (orange tick).
        let json = r#"{"type":"turn.completed","usage":{}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Result);
    }

    #[test]
    fn classify_codex_turn_failed_is_error() {
        let json = r#"{"type":"turn.failed","error":{"message":"oops"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Error);
    }

    #[test]
    fn classify_codex_error_event_is_error() {
        // Top-level `Error` event (not `item.completed{error}`).
        let json = r#"{"type":"error","message":"boom"}"#;
        // This matches BOTH the local `ClaudeMessage::Error` shape and the
        // typed `CodexEvent::Error` shape. The Claude path wins because it's
        // checked first and `ClaudeMessage::Error` is a recognized variant —
        // the result is still `Error`, just sourced from the Claude arm.
        assert_eq!(classify_output_msg_type(json), ActivityTag::Error);
    }

    #[test]
    fn classify_codex_streaming_deltas_are_unknown() {
        // Streaming deltas don't render visible cards, so they shouldn't
        // light up the sparkline either — they fall through to Unknown.
        let json = r#"{"type":"item/reasoning/textDelta","params":{"delta":"…"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Unknown);
        let json = r#"{"type":"item/plan/delta","params":{"delta":"…"}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Unknown);
        let json = r#"{"type":"thread.started","thread_id":"t1"}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Unknown);
        let json = r#"{"type":"turn.started"}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Unknown);
    }

    #[test]
    fn classify_antigravity_step_update_is_assistant() {
        let json = r#"{"type":"antigravity_event","event":"step_update","step_kind":"message","text":"working"}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_antigravity_terminal_is_result_or_error() {
        let ok =
            r#"{"type":"antigravity_turn_completed","is_error":false,"stop_reason":"complete"}"#;
        let err = r#"{"type":"antigravity_turn_completed","is_error":true,"stop_reason":"failed"}"#;
        assert_eq!(classify_output_msg_type(ok), ActivityTag::Result);
        assert_eq!(classify_output_msg_type(err), ActivityTag::Error);
    }

    // --- classify_muse_event: Muse ticks reuse Claude palette ---

    #[test]
    fn classify_muse_task_lifecycle_started_is_assistant() {
        let json = r#"{"type":"muse_record","payload_type":"task.lifecycle.started","causation_id":"c1","payload":{"kind":"task_lifecycle","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"task_id":"t1","task_stream":{"kind":"task","id":"t1"},"event":{"kind":"started","task_id":"t1"}}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
        assert_eq!(classify_muse_event(json), Some(ActivityTag::Assistant));
    }

    #[test]
    fn classify_muse_task_stream_linked_is_assistant() {
        let json = r#"{"type":"muse_record","payload_type":"task.stream.linked","causation_id":"c1","payload":{"kind":"task_stream_linked","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"task_id":"t1","task_stream":{"kind":"task","id":"t1"}}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Assistant);
    }

    #[test]
    fn classify_muse_tool_result_success_is_assistant_and_failure_is_error() {
        let ok = r#"{"type":"muse_record","payload_type":"tool.result","causation_id":"c1","payload":{"kind":"tool_result","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"call_id":"c1","correlation_facts":{"tool_name":"bash","outcome":"success"},"text":"ok"}}"#;
        let fail = r#"{"type":"muse_record","payload_type":"tool.result","causation_id":"c1","payload":{"kind":"tool_result","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"call_id":"c1","correlation_facts":{"tool_name":"bash","outcome":"failure"},"text":"boom"}}"#;
        assert_eq!(classify_output_msg_type(ok), ActivityTag::Assistant);
        assert_eq!(classify_output_msg_type(fail), ActivityTag::Error);
    }

    #[test]
    fn classify_muse_run_terminal_completed_is_result_and_failed_is_error() {
        let completed = r##"{"type":"muse_record","payload_type":"run.terminal.completed","causation_id":"c1","payload":{"kind":"run_terminal","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"terminal":"completed","text":"Answer hello"}}"##;
        let failed = r#"{"type":"muse_record","payload_type":"run.terminal.failed","causation_id":"c1","payload":{"kind":"run_terminal","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"terminal":"failed","reason":"oops"}}"#;
        assert_eq!(classify_output_msg_type(completed), ActivityTag::Result);
        assert_eq!(classify_muse_event(completed), Some(ActivityTag::Result));
        assert_eq!(classify_output_msg_type(failed), ActivityTag::Error);
    }

    #[test]
    fn classify_muse_run_terminal_authoritative_over_payload_type() {
        // payload_type says completed but payload.terminal says failed — the
        // typed `RunTerminal.terminal` field must win, not the envelope string.
        let mismatch = r#"{"type":"muse_record","payload_type":"run.terminal.completed","causation_id":"c1","payload":{"kind":"run_terminal","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"terminal":"failed","reason":"oops"}}"#;
        assert_eq!(classify_muse_event(mismatch), Some(ActivityTag::Error));
        assert_eq!(classify_output_msg_type(mismatch), ActivityTag::Error);
        // Opposite: payload_type says failed but terminal says completed → Result.
        let mismatch2 = r#"{"type":"muse_record","payload_type":"run.terminal.failed","causation_id":"c1","payload":{"kind":"run_terminal","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"terminal":"completed","text":"hi"}}"#;
        assert_eq!(classify_muse_event(mismatch2), Some(ActivityTag::Result));
        assert_eq!(classify_output_msg_type(mismatch2), ActivityTag::Result);
    }

    #[test]
    fn classify_muse_lifecycle_failed_is_error() {
        let json = r#"{"type":"muse_record","payload_type":"task.lifecycle.failed","causation_id":"c1","payload":{"kind":"task_lifecycle","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"task_id":"t1","task_stream":{"kind":"task","id":"t1"},"event":{"kind":"failed","task_id":"t1","reason":"oops"}}}"#;
        assert_eq!(classify_output_msg_type(json), ActivityTag::Error);
    }

    #[test]
    fn classify_muse_bookkeeping_has_no_tick() {
        // run.model.configured / command.received are bookkeeping — suppressed
        // (no sparkline tick), distinct from Unknown gray.
        let json = r#"{"type":"muse_record","payload_type":"run.model.configured","causation_id":"c1","payload":{"kind":"model_configured","command_id":"c1","run_stream":{"kind":"run","id":"r1"},"model_id":"m1","display_label":"m1","profile_id":"p1","provider_id":"prov","source":"startup"}}"#;
        assert_eq!(classify_muse_event(json), Some(ActivityTag::Suppressed));
        assert_eq!(classify_output_msg_type(json), ActivityTag::Suppressed);
        assert_eq!(ActivityTag::Suppressed.tick_css(), None);
        assert!(ActivityTag::Suppressed.is_suppressed());
        assert!(!ActivityTag::Suppressed.is_range_marker());
    }

    // --- latest_turn_activity ---

    #[test]
    fn is_claude_awaiting_true_when_last_signal_is_result() {
        let msgs = [
            r#"{"type":"user","content":"q"}"#.to_string(),
            r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[]},"session_id":"01890000-0000-7000-8000-000000000001"}"#.to_string(),
            r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"duration_api_ms":1,"num_turns":1,"session_id":"01890000-0000-7000-8000-000000000001","total_cost_usd":0.0}"#.to_string(),
        ];
        assert_eq!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Claude),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_claude_awaiting_false_when_last_signal_is_assistant() {
        let msgs = [
            r#"{"type":"user","content":"q"}"#.to_string(),
            r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[]},"session_id":"01890000-0000-7000-8000-000000000001"}"#.to_string(),
        ];
        assert_ne!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Claude),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_claude_awaiting_skips_noise_types_when_finding_last_signal() {
        // Portal / error / system messages don't gate awaiting — the last
        // result before any of those still counts.
        let msgs = [
            r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"duration_api_ms":1,"num_turns":1,"session_id":"01890000-0000-7000-8000-000000000001","total_cost_usd":0.0}"#.to_string(),
            r#"{"type":"portal","content":[{"type":"text","text":"x"}]}"#.to_string(),
            r#"{"type":"error","error":{"type":"api_error","message":"y"}}"#.to_string(),
        ];
        assert_eq!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Claude),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_claude_awaiting_false_for_empty_history() {
        let msgs: Vec<String> = vec![];
        assert_ne!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Claude),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_awaiting_true_for_muse_terminal_completed() {
        let msgs = [
            r#"{"type":"muse_record","payload_type":"run.terminal.completed","payload":{"status":"completed"}}"#.to_string(),
        ];
        assert_eq!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Muse),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_awaiting_true_for_muse_terminal_failed() {
        let msgs = [
            r#"{"type":"muse_record","payload_type":"run.terminal.failed","payload":{"status":"failed"}}"#.to_string(),
        ];
        assert_eq!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Muse),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_awaiting_false_for_muse_working_record() {
        let msgs = [
            r#"{"type":"muse_record","payload_type":"task.started","payload":{"task_id":"1"}}"#
                .to_string(),
        ];
        assert_ne!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Muse),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_awaiting_true_for_codex_turn_completed() {
        let msgs = [
            r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":2}}"#.to_string(),
        ];
        assert_eq!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Codex),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_awaiting_true_for_antigravity_turn_completed() {
        let msgs = [
            r#"{"type":"antigravity_event","event":"step_update","step_kind":"message","text":"working"}"#.to_string(),
            r#"{"type":"antigravity_turn_completed","is_error":false,"stop_reason":"complete"}"#.to_string(),
        ];
        assert_eq!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Antigravity),
            Some(TurnActivity::AwaitingInput)
        );
    }

    #[test]
    fn is_awaiting_false_for_antigravity_working_event() {
        let msgs = [
            r#"{"type":"antigravity_event","event":"step_update","step_kind":"message","text":"working"}"#.to_string(),
        ];
        assert_ne!(
            latest_turn_activity(msgs.iter(), shared::AgentType::Antigravity),
            Some(TurnActivity::AwaitingInput)
        );
    }

    // --- extract_user_text ---

    #[test]
    fn extract_user_text_prefers_top_level_content() {
        let m: ClaudeMessage =
            serde_json::from_str(r#"{"type":"user","content":"hello"}"#).unwrap();
        assert_eq!(extract_user_text(&m).as_deref(), Some("hello"));
    }

    #[test]
    fn extract_user_text_falls_back_to_concatenated_text_blocks() {
        let m: ClaudeMessage = serde_json::from_str(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"foo"},{"type":"text","text":"bar"}]},"session_id":"01890000-0000-7000-8000-000000000001"}"#,
        )
        .unwrap();
        assert_eq!(extract_user_text(&m).as_deref(), Some("foobar"));
    }

    #[test]
    fn extract_user_text_returns_none_for_non_user_variant() {
        let m: ClaudeMessage = serde_json::from_str(
            r#"{"type":"system","subtype":"init","session_id":"01890000-0000-7000-8000-000000000001"}"#,
        )
        .unwrap();
        assert_eq!(extract_user_text(&m), None);
    }

    #[test]
    fn extract_user_text_returns_none_when_no_text_blocks_and_no_top_level_content() {
        let m: ClaudeMessage =
            serde_json::from_str(r#"{"type":"user","message":{"role":"user","content":[]},"session_id":"01890000-0000-7000-8000-000000000001"}"#).unwrap();
        assert_eq!(extract_user_text(&m), None);
    }

    // --- message_type_tag ---

    #[test]
    fn message_type_tag_returns_expected_variant_for_each_claude_shape() {
        assert_eq!(
            message_type_tag(
                &serde_json::from_str::<ClaudeMessage>(
                    r#"{"type":"system","subtype":"init","session_id":"01890000-0000-7000-8000-000000000001"}"#
                )
                .unwrap()
            ),
            ActivityTag::System
        );
        assert_eq!(
            message_type_tag(
                &serde_json::from_str::<ClaudeMessage>(r#"{"type":"user","content":"x"}"#).unwrap()
            ),
            ActivityTag::User
        );
        assert_eq!(
            message_type_tag(
                &serde_json::from_str::<ClaudeMessage>(
                    r#"{"type":"error","error":{"type":"api_error","message":"x"}}"#
                )
                .unwrap()
            ),
            ActivityTag::Error
        );
    }
}
