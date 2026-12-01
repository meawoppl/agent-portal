//! Thinking-family grouping: `thinking_tokens` markers collapse into one
//! counted chip, and the odometer seeds carry across visible group boundaries.

use super::super::grouping::{self, GroupCategory, MessageGroup};
use super::fixtures::{
    group_for_tests, read_tool_result_user_message, rendered_vec, result_message,
    thinking_tokens_message,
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

/// The condensed chip shows a token estimate, not a pulse count: each
/// marker reports the cumulative `estimated_tokens`, so the run's peak
/// (last) value is the burst total.
#[test]
fn thinking_tokens_estimate_returns_peak() {
    let messages = vec![
        thinking_tokens_message(50),
        thinking_tokens_message(150),
        thinking_tokens_message(250),
    ];
    assert_eq!(
        grouping::thinking_tokens_estimate(&rendered_vec(&messages), shared::AgentType::Claude),
        250
    );
    // No markers / unparseable input yields 0 (chip hides).
    assert_eq!(
        grouping::thinking_tokens_estimate(&[], shared::AgentType::Claude),
        0
    );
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
fn thinking_seed_carries_across_visible_splits_and_resets_on_terminator() {
    let groups = group_for_tests(&[
        thinking_tokens_message(150),
        super::fixtures::portal_text_message("A separate visible activity"),
        thinking_tokens_message(400),
        result_message(),
        thinking_tokens_message(60),
    ]);
    assert_eq!(
        grouping::thinking_chip_starts(&groups, shared::AgentType::Claude),
        vec![0, 0, 150, 0, 0]
    );
}
