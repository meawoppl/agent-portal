pub(crate) mod claude_view;
mod dispatch;
mod group_renderer;
mod grouping;
mod renderers;
#[cfg(test)]
mod tests;
pub mod turn_metrics_footer;
pub mod types;
pub use types::RenderedMessage;

use std::collections::HashMap;
use std::rc::Rc;
use uuid::Uuid;
use yew::prelude::*;

use dispatch::FrameRenderContext;
pub use group_renderer::MessageGroupRenderer;
pub use grouping::{
    group_is_turn_terminator, group_messages, reuse_unchanged_groups, MessageGroup,
};
pub(crate) use renderers::push_tool_snapshot;
pub(crate) use renderers::CredentialPromptHost;
pub use renderers::{live_assistant_label, render_live_assistant, render_live_assistant_parts};

/// Format the typed sidecar's display clock as local time.
/// Takes an already-extracted timestamp rather than raw
/// message JSON so the renderer only reads the typed sidecar once.
pub(super) fn local_timestamp(iso: &str) -> Option<String> {
    let ms = message_time_millis(iso)?;
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms as f64));
    let local = date
        .to_locale_string("default", &js_sys::Object::new())
        .as_string()?;
    // JavaScript reports UTC minus local time, for the date being displayed.
    let offset = utc_offset_label(-date.get_timezone_offset() as i32);
    Some(format!("{local} ({offset})"))
}

fn message_time_millis(iso: &str) -> Option<i64> {
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(iso) {
        return Some(time.timestamp_millis());
    }
    // The server's replay clock is UTC serialized without a zone suffix.
    chrono::NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|time| time.and_utc().timestamp_millis())
}

fn utc_offset_label(minutes_east: i32) -> String {
    let sign = if minutes_east < 0 { '-' } else { '+' };
    let minutes = minutes_east.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    #[test]
    fn server_and_source_clocks_represent_the_same_instant() {
        let expected = message_time_millis("2026-12-10T03:04:05.123456Z").unwrap();
        for clock in [
            "2026-12-10T03:04:05.123456",
            "2026-12-09T19:04:05.123456-08:00",
            "2026-12-10T08:49:05.123456+05:45",
        ] {
            assert_eq!(message_time_millis(clock), Some(expected));
        }
        assert_eq!(message_time_millis("invalid"), None);
    }

    #[test]
    fn signed_offsets_include_minutes() {
        for (minutes, expected) in [
            (0, "UTC+00:00"),
            (-480, "UTC-08:00"),
            (-210, "UTC-03:30"),
            (345, "UTC+05:45"),
        ] {
            assert_eq!(utc_offset_label(minutes), expected);
        }
    }
}

// --- Components ---

#[derive(Properties, PartialEq)]
pub struct MessageRendererProps {
    pub message: RenderedMessage,
    pub session_id: Uuid,
    #[prop_or_default]
    pub agent_type: shared::AgentType,
    #[prop_or_default]
    pub current_user_id: Option<String>,
    /// Per-turn metrics for the terminator card this `MessageRenderer` is
    /// rendering, if any. Populated by `SessionView::view()` when the
    /// message is the Nth `Result` / `turn.completed` / `turn.failed` and
    /// `SessionView.turn_metrics` has an Nth entry. The renderer ignores it
    /// for non-terminator shapes; terminator renderers (`render_result_message`
    /// for Claude, the dispatch arm for `CodexEvent::TurnCompleted` /
    /// `TurnFailed` for Codex) append a `<div class="turn-metrics-footer">`
    /// chip strip below the existing stats bar when present.
    #[prop_or_default]
    pub turn_metrics: Option<shared::TurnMetrics>,
    #[prop_or_default]
    pub continuation_statuses: Rc<HashMap<Uuid, String>>,
    #[prop_or_default]
    pub on_schedule_continuation: Callback<Uuid>,
    /// Starts the launcher-mediated Claude sign-in flow when an authentication
    /// failure card offers recovery. Absent for non-Claude, shared, or
    /// launcher-detached sessions.
    #[prop_or_default]
    pub on_claude_login: Option<Callback<()>>,
}

#[function_component(MessageRenderer)]
pub fn message_renderer(props: &MessageRendererProps) -> Html {
    let ts = props.message.display_iso().and_then(local_timestamp);
    dispatch::render_frame(FrameRenderContext {
        message: &props.message,
        agent_type: props.agent_type,
        session_id: props.session_id,
        timestamp: ts.as_deref(),
        current_user_id: props.current_user_id.as_deref(),
        turn_metrics: props.turn_metrics.as_ref(),
        continuation_statuses: &props.continuation_statuses,
        on_schedule_continuation: props.on_schedule_continuation.clone(),
        on_claude_login: props.on_claude_login.clone(),
    })
}

// --- Utility functions (used by renderers and tool_renderers) ---

/// Short display name for a Codex model id, the counterpart of
/// [`shorten_model_name`]: `gpt-<version>[-<family>...]` becomes
/// `"<Family> <version>"` (`gpt-5.6-sol` -> `Sol 5.6`, `gpt-6-astra` ->
/// `Astra 6`). The generic `codex` family word and date stamps are dropped, so
/// `gpt-5.5-codex` is just `5.5`. `None` when the id isn't `gpt-<number>...`.
pub(crate) fn shorten_codex_model_name(model: &str) -> Option<String> {
    let mut parts = model.strip_prefix("gpt-")?.split('-');
    let version = parts
        .next()
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))?;
    let family: Vec<String> = parts
        .filter(|p| {
            !p.is_empty()
                && !p.eq_ignore_ascii_case("codex")
                && !p.chars().all(|c| c.is_ascii_digit())
        })
        .map(|p| {
            let mut chars = p.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        })
        .collect();
    Some(if family.is_empty() {
        version.to_string()
    } else {
        format!("{} {version}", family.join(" "))
    })
}

/// The Codex name tag: `"Codex - Sol 5.6"` once the session's model is known,
/// plain `"Codex"` before then (or for a model id this can't shorten).
pub(crate) fn codex_label(model: Option<&str>) -> String {
    match model.and_then(shorten_codex_model_name) {
        Some(name) => format!("Codex - {name}"),
        None => "Codex".to_string(),
    }
}

pub(crate) fn shorten_model_name(model: &str) -> Option<String> {
    if model.is_empty() || model.starts_with('<') {
        return None;
    }

    let extract_version = |model: &str| -> Option<String> {
        let parts: Vec<&str> = model.split('-').collect();
        for i in 0..parts.len().saturating_sub(1) {
            let minor_digits: String = parts[i + 1]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if minor_digits.len() >= 8 {
                continue;
            }
            if let (Ok(major), Ok(minor)) = (parts[i].parse::<u32>(), minor_digits.parse::<u32>()) {
                if parts[i + 1].len() >= 8 {
                    continue;
                }
                return Some(format!("{}.{}", major, minor));
            }
        }
        None
    };

    // Single-part versions (e.g. `claude-fable-5`): a lone short numeric
    // segment, skipping 8-digit date stamps.
    let extract_major = |model: &str| -> Option<String> {
        model
            .split('-')
            .filter(|p| !p.is_empty() && p.len() < 8)
            .find(|p| p.chars().all(|c| c.is_ascii_digit()))
            .map(|p| p.to_string())
    };

    const FAMILIES: [(&str, &str); 5] = [
        ("opus", "Opus"),
        ("sonnet", "Sonnet"),
        ("haiku", "Haiku"),
        ("fable", "Fable"),
        ("mythos", "Mythos"),
    ];

    let family = FAMILIES
        .iter()
        .find(|(needle, _)| model.contains(needle))
        .map(|(_, name)| *name);

    Some(match family {
        Some(name) => match extract_version(model).or_else(|| extract_major(model)) {
            Some(v) => format!("{} {}", name, v),
            None => name.to_string(),
        },
        None => model.split('-').next().unwrap_or(model).to_string(),
    })
}
