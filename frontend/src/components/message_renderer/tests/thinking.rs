//! Thinking-family grouping: `thinking_tokens` markers collapse into one
//! counted chip without breaking the reply.

use super::super::group_renderer::{thinking_line, ThinkingRun};
use super::super::grouping::{GroupCategory, MessageGroup};
use super::super::renderers::BareThinking;
use super::fixtures::{
    group_for_tests, read_tool_result_user_message, rendered, thinking_tokens_message,
};

/// A run of `thinking_tokens` markers must collapse into a single
/// assistant group (one counted chip), not one empty badge per marker —
/// the regression target for the "wall of THINKING_TOKENS badges" symptom.
#[test]
fn serial_thinking_tokens_collapse_into_one_group() {
    let messages = vec![
        thinking_tokens_message(50),
        thinking_tokens_message(150),
        thinking_tokens_message(250),
    ];
    let groups = group_for_tests(&messages);
    assert_eq!(groups.len(), 1);
    match &groups[0] {
        MessageGroup::IdentityGroup {
            category: GroupCategory::Assistant,
            messages,
            label,
            ..
        } => {
            assert_eq!(messages.len(), 3);
            assert_eq!(label, "Claude");
        }
        other => panic!("expected assistant run, got {:?}", other),
    }
}

/// Thinking counters remain inside the same reply around intervening tools.
#[test]
fn thinking_bursts_do_not_split_assistant_messages() {
    let groups = group_for_tests(&[
        super::fixtures::assistant_with_tool_use("toolu_01", "Read"),
        thinking_tokens_message(50),
        read_tool_result_user_message("toolu_01"),
        thinking_tokens_message(150),
        super::fixtures::assistant_with_tool_use("toolu_02", "Read"),
    ]);
    assert!(matches!(&groups[..], [MessageGroup::IdentityGroup {
        category: GroupCategory::Assistant, label, messages, ..
    }] if label == "Claude - Sonnet 4.5" && messages.len() == 5));
}

#[test]
fn replay_and_live_updates_have_distinct_presentation_provenance() {
    let replay = rendered(thinking_tokens_message(150));
    let live = replay.clone().into_live();
    assert!(!replay.is_live());
    assert!(live.is_live());
    assert_ne!(
        live, replay,
        "the group cache must not retain the live flag on replay"
    );
}

fn assistant_thinking(thinking: &str, duration: &str) -> String {
    format!(
        r#"{{"type":"assistant","message":{{"id":"msg_1","type":"message","role":"assistant","model":"claude-opus-5-5","content":[{{"type":"thinking","thinking":"{thinking}","signature":"sig"}}],"stop_reason":null,"stop_sequence":null,"usage":null}},"session_id":"01890000-0000-7000-8000-000000000001"{duration}}}"#
    )
}

fn bare(json: String) -> Option<BareThinking> {
    rendered(json)
        .facts(shared::AgentType::Claude)
        .bare_thinking
        .clone()
}

/// A thinking-only assistant frame joins the thinking line, carrying its
/// duration and, when the model showed it, its trimmed text.
#[test]
fn thinking_only_frames_are_marked_for_the_thinking_line() {
    assert_eq!(
        bare(assistant_thinking("", r#","thinking_duration_ms":1300"#)),
        Some(BareThinking {
            text: None,
            duration_ms: Some(1300)
        })
    );
    assert_eq!(
        bare(assistant_thinking("  ", "")),
        Some(BareThinking {
            text: None,
            duration_ms: None
        })
    );
    assert_eq!(
        bare(assistant_thinking("\\nWeighing two designs\\n\\n", "")),
        Some(BareThinking {
            text: Some("Weighing two designs".into()),
            duration_ms: None
        })
    );
}

/// The reported turn: two estimate bursts, an omitted block that ends the
/// first, and a text block that ends the second. One line, summed tokens,
/// summed duration, and the text folded under it exactly once.
#[test]
fn consecutive_thinking_renders_as_one_line() {
    let messages: Vec<_> = [
        thinking_tokens_message(300),
        thinking_tokens_message(500),
        assistant_thinking("", r#","thinking_duration_ms":9600"#),
        thinking_tokens_message(100),
        thinking_tokens_message(234),
        assistant_thinking("HOME points at root", r#","thinking_duration_ms":7"#),
    ]
    .into_iter()
    .map(rendered)
    .collect();
    let run = ThinkingRun::collect(&messages, 0, shared::AgentType::Claude);
    assert_eq!(
        run,
        ThinkingRun {
            tokens: Some(734),
            completed: true,
            duration_ms: Some(9607),
            texts: vec!["HOME points at root".into()],
            last: 5,
            ends_with_estimate: false,
        }
    );

    // `last` covers the text frame, so the group renders it only here.
    let html = thinking_line("k".into(), &run, false);
    let text = super::super::renderers::visible_text(&html);
    assert_eq!(text.matches("thinking completed").count(), 1, "{text}");
    assert!(text.contains("thinking completed in 9.6s"), "{text}");
    assert_eq!(text.matches("HOME points at root").count(), 1, "{text}");
    assert!(!text.contains("thought for"), "{text}");
}

/// Visible assistant text or a tool call between thinking frames ends the
/// run: each side gets its own line, and the frame between is left to render.
#[test]
fn text_or_tool_call_between_thinking_keeps_separate_lines() {
    let text_reply = r#"{"type":"assistant","message":{"id":"msg_2","type":"message","role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"Checking the config."}],"stop_reason":null,"stop_sequence":null,"usage":null},"session_id":"01890000-0000-7000-8000-000000000001"}"#;
    for between in [
        text_reply.to_string(),
        super::fixtures::assistant_with_tool_use("toolu_01", "Read"),
    ] {
        let messages: Vec<_> = [
            thinking_tokens_message(100),
            assistant_thinking("", r#","thinking_duration_ms":1200"#),
            between,
            thinking_tokens_message(200),
            assistant_thinking("second pass", r#","thinking_duration_ms":800"#),
        ]
        .into_iter()
        .map(rendered)
        .collect();
        let first = ThinkingRun::collect(&messages, 0, shared::AgentType::Claude);
        assert_eq!(
            (first.last, first.tokens, first.duration_ms),
            (1, Some(100), Some(1200))
        );
        assert!(first.texts.is_empty());
        let second = ThinkingRun::collect(&messages, 3, shared::AgentType::Claude);
        assert_eq!(
            (second.last, second.tokens, second.duration_ms),
            (4, Some(200), Some(800))
        );
        assert_eq!(second.texts, vec!["second pass".to_string()]);
        let none = ThinkingRun::collect(&messages, 2, shared::AgentType::Claude);
        assert_eq!(none.tokens, None, "a non-thinking frame starts no run");
        assert!(!none.completed);
    }
}

/// A frame gap is not thinking time.
#[test]
fn sub_100ms_durations_are_not_shown() {
    use super::super::renderers::shown_thinking_duration;
    assert_eq!(shown_thinking_duration(Some(7)), None);
    assert_eq!(shown_thinking_duration(Some(100)), Some(100));
    assert_eq!(shown_thinking_duration(None), None);
}

/// An omitted thinking block that also carries something else the reply
/// renders (an interrupted badge, an API error) keeps its own rendering, so
/// folding never drops a badge, an error or a sign-in action.
#[test]
fn omitted_thinking_with_badges_or_errors_is_not_folded() {
    for extra in [
        r#","aborted":true"#,
        r#","resumed_from_incomplete_thinking":true"#,
        r#","api_error":"rate_limit""#,
        r#","error":"authentication_failed""#,
    ] {
        assert_eq!(bare(assistant_thinking("", extra)), None, "{extra}");
    }
}
