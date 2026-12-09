//! Claude background-task frames: a finished task collapses to its
//! completion card, the way a Codex item's lifecycle frames collapse.

use super::super::grouping::MessageGroup;
use super::fixtures::{
    assistant_with_tool_use, group_for_tests, read_tool_result_user_message, result_message,
    user_text_message,
};

const TEXT: &str = "Check whether the host is reachable";

fn task_started(task_id: &str, run_id: &str) -> String {
    serde_json::json!({
        "type": "system",
        "subtype": "task_started",
        "session_id": "s-1",
        "task_id": task_id,
        "run_id": run_id,
        "task_type": "local_bash",
        "description": TEXT,
        "uuid": format!("u-{task_id}-{run_id}")
    })
    .to_string()
}

fn task_notification(task_id: &str, run_id: &str, status: &str, summary: &str) -> String {
    serde_json::json!({
        "type": "system",
        "subtype": "task_notification",
        "session_id": "s-1",
        "task_id": task_id,
        "run_id": run_id,
        "status": status,
        "summary": summary,
        "output_file": null
    })
    .to_string()
}

fn completed(task_id: &str, run_id: &str) -> String {
    task_notification(task_id, run_id, "completed", TEXT)
}

fn single_contents(groups: &[MessageGroup]) -> Vec<String> {
    groups
        .iter()
        .map(|group| match group {
            MessageGroup::Single(message) => message.content().to_string(),
            other => panic!("expected Single, got {:?}", other),
        })
        .collect()
}

#[test]
fn finished_task_renders_only_its_completion() {
    let done = completed("t-1", "r-1");
    let groups = group_for_tests(&[task_started("t-1", "r-1"), done.clone()]);
    assert_eq!(single_contents(&groups), vec![done]);
}

#[test]
fn running_task_keeps_its_started_card() {
    let started = task_started("t-1", "r-1");
    let other_done = completed("t-2", "r-9");
    let groups = group_for_tests(&[started.clone(), other_done.clone()]);
    assert_eq!(single_contents(&groups), vec![started, other_done]);
}

/// A completion of run A that arrives after run B started (late or
/// replayed) must not hide B: pairing is by `run_id`, not position.
#[test]
fn late_completion_of_an_earlier_run_does_not_hide_a_resumed_run() {
    let resumed = task_started("t-1", "r-2");
    let late_done = completed("t-1", "r-1");
    let groups = group_for_tests(&[
        task_started("t-1", "r-1"),
        resumed.clone(),
        late_done.clone(),
    ]);
    assert_eq!(single_contents(&groups), vec![resumed, late_done]);
}

/// Only a terminal status ends a run; a progress notification doesn't.
#[test]
fn progress_notification_does_not_close_a_task() {
    let started = task_started("t-1", "r-1");
    let progress = task_notification("t-1", "r-1", "running", TEXT);
    let groups = group_for_tests(&[started.clone(), progress.clone()]);
    assert_eq!(single_contents(&groups), vec![started, progress]);
}

/// A withheld handback card shows no text, even when its raw summary (harness
/// notes for the model) happens to repeat the description, so hiding the
/// start would lose the description: both cards stay.
#[test]
fn withheld_handback_keeps_the_start_even_with_a_matching_raw_summary() {
    let started = task_started("t-1", "r-1");
    let mut withheld: serde_json::Value = serde_json::from_str(&completed("t-1", "r-1")).unwrap();
    withheld["handback"] = serde_json::json!("withheld");
    let withheld = withheld.to_string();
    let groups = group_for_tests(&[started.clone(), withheld.clone()]);
    assert_eq!(single_contents(&groups), vec![started, withheld]);
}

/// When the completion says something different (a sub-agent's report),
/// hiding the start would lose its description, so both cards stay.
#[test]
fn differing_summary_keeps_both_cards() {
    let started = task_started("t-1", "r-1");
    let report = task_notification("t-1", "r-1", "completed", "Found three hosts.");
    let groups = group_for_tests(&[started.clone(), report.clone()]);
    assert_eq!(single_contents(&groups), vec![started, report]);
}

fn task_progress(task_id: &str) -> String {
    serde_json::json!({
        "type": "system",
        "subtype": "task_progress",
        "session_id": "s-1",
        "task_id": task_id,
        "description": TEXT,
        "usage": {"total_tokens": 10, "tool_uses": 1, "duration_ms": 100}
    })
    .to_string()
}

fn assistant_labels(groups: &[MessageGroup]) -> Vec<String> {
    groups
        .iter()
        .filter_map(|group| match group {
            MessageGroup::IdentityGroup { label, .. } => Some(label.clone()),
            MessageGroup::Single(_) => None,
        })
        .collect()
}

/// A progress tick renders nothing, so it must not split the assistant run
/// between a tool call and its result.
#[test]
fn progress_tick_does_not_split_the_assistant_run() {
    let groups = group_for_tests(&[
        assistant_with_tool_use("tool-1", "Bash"),
        task_progress("t-1"),
        read_tool_result_user_message("tool-1"),
    ]);
    assert_eq!(assistant_labels(&groups), vec!["Claude - Sonnet 4.5"]);
    assert_eq!(groups.len(), 1);
}

fn task_updated(task_id: &str) -> String {
    serde_json::json!({
        "type": "system",
        "subtype": "task_updated",
        "session_id": "s-1",
        "task_id": task_id,
        "patch": {"status": "running"}
    })
    .to_string()
}

fn background_tasks_changed(task_id: &str) -> String {
    serde_json::json!({
        "type": "system",
        "subtype": "background_tasks_changed",
        "session_id": "s-1",
        "tasks": [{"task_id": task_id, "status": "running", "description": TEXT}]
    })
    .to_string()
}

/// Task-state bookkeeping frames are hidden without splitting the reply, and
/// the started/completed cards around them still render.
#[test]
fn task_state_frames_are_hidden_without_splitting_the_reply() {
    let started = task_started("t-1", "r-1");
    let done = task_notification("t-1", "r-1", "completed", "Host reachable.");
    let groups = group_for_tests(&[
        assistant_with_tool_use("tool-1", "Bash"),
        started.clone(),
        task_updated("t-1"),
        background_tasks_changed("t-1"),
        read_tool_result_user_message("tool-1"),
        done.clone(),
    ]);
    let [MessageGroup::IdentityGroup { messages, .. }] = groups.as_slice() else {
        panic!("expected one assistant reply, got {groups:?}");
    };
    let contents: Vec<&str> = messages.iter().map(|message| message.content()).collect();
    assert_eq!(contents.len(), 4);
    assert_eq!(contents[1], started);
    assert_eq!(contents[3], done);
}

#[test]
fn task_and_rate_limit_notices_stay_in_one_reply_in_order() {
    let frames = [
        assistant_with_tool_use("tool-1", "Bash"),
        task_started("t-1", "r-1"),
        serde_json::json!({
            "type": "rate_limit_event",
            "session_id": "01890000-0000-7000-8000-000000000001",
            "uuid": "rate-1",
            "rate_limit_info": {"status": "allowed"}
        })
        .to_string(),
        read_tool_result_user_message("tool-1"),
        task_notification("t-1", "r-1", "completed", "Host reachable."),
        assistant_with_tool_use("tool-2", "Bash"),
    ];
    let groups = group_for_tests(&frames);
    let [MessageGroup::IdentityGroup {
        messages, label, ..
    }] = groups.as_slice()
    else {
        panic!("expected one assistant reply, got {groups:?}");
    };
    assert_eq!(label, "Claude - Sonnet 4.5");
    assert_eq!(
        messages
            .iter()
            .map(|message| message.content())
            .collect::<Vec<_>>(),
        frames.iter().map(String::as_str).collect::<Vec<_>>()
    );
    for (index, expected) in [
        (1, "Task Started"),
        (2, "Rate Limit"),
        (4, "Task Completed"),
    ] {
        let rendered = super::super::dispatch::render_identity_group_part(
            &messages[index],
            shared::AgentType::Claude,
            uuid::Uuid::nil(),
            &Default::default(),
            yew::Callback::noop(),
            None,
        )
        .expect("notice should render inline");
        assert!(super::super::renderers::visible_text(&rendered).contains(expected));
    }
}

#[test]
fn task_notice_after_a_result_stays_standalone() {
    let notice = task_started("t-1", "r-1");
    let groups = group_for_tests(&[
        assistant_with_tool_use("tool-1", "Bash"),
        result_message(),
        notice.clone(),
    ]);
    assert!(matches!(&groups[2], MessageGroup::Single(message) if message.content() == notice));
}

/// The carried label ends with the turn: a model-less group after a result
/// or a user prompt is not given the previous turn's model.
#[test]
fn model_label_does_not_cross_a_turn_boundary() {
    for boundary in [result_message(), user_text_message("next task")] {
        let groups = group_for_tests(&[
            assistant_with_tool_use("tool-1", "Bash"),
            boundary,
            read_tool_result_user_message("tool-2"),
        ]);
        let labels = assistant_labels(&groups);
        assert_eq!(
            labels.first().map(String::as_str),
            Some("Claude - Sonnet 4.5")
        );
        assert_eq!(labels.last().map(String::as_str), Some("Claude"));
    }
}
