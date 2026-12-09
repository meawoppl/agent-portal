//! Thinking-family grouping: `thinking_tokens` markers collapse into one
//! counted chip without breaking the reply.

use super::super::grouping::{GroupCategory, MessageGroup};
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

/// An assistant frame that is only an omitted thinking block carries nothing
/// but its duration, so it is marked to render on the chip's line; thinking
/// with text keeps its own box.
#[test]
fn only_omitted_thinking_is_folded_onto_the_chip_line() {
    let omitted = rendered(assistant_thinking("", r#","thinking_duration_ms":1300"#));
    assert_eq!(
        omitted.facts(shared::AgentType::Claude).omitted_thinking,
        Some(Some(1300))
    );
    let undated = rendered(assistant_thinking("  ", ""));
    assert_eq!(
        undated.facts(shared::AgentType::Claude).omitted_thinking,
        Some(None)
    );
    let visible = rendered(assistant_thinking("Weighing two designs", ""));
    assert_eq!(
        visible.facts(shared::AgentType::Claude).omitted_thinking,
        None
    );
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
        let message = rendered(assistant_thinking("", extra));
        assert_eq!(
            message.facts(shared::AgentType::Claude).omitted_thinking,
            None,
            "{extra}"
        );
    }
}
