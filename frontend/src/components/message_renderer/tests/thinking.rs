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
