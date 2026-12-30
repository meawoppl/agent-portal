//! Transcript parity with Claude and Codex, checked against the provider frame
//! fixtures captured from live `localharness` sessions. Cases marked
//! *synthetic* have no live capture and exercise the documented wire shapes.

use super::*;
use serde_json::json;
use yew::virtual_dom::VNode;

const THINKING_AND_REPLY: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shared/tests/fixtures/provider_frames/antigravity/thinking_and_reply.json"
));
const TOOL_CALLS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shared/tests/fixtures/provider_frames/antigravity/tool_calls_and_results.json"
));
const ERRORS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shared/tests/fixtures/provider_frames/antigravity/errors.json"
));
/// *Synthetic*: the frames the adapter emits for a tool failure the model
/// recovers from, with a subagent error alongside (see the fixture's note).
const RECOVERED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shared/tests/fixtures/provider_frames/antigravity/recovered_tool_failure.json"
));

fn frames(fixture: &str) -> Vec<Value> {
    let value: Value = serde_json::from_str(fixture).unwrap();
    match value {
        Value::Array(frames) => frames,
        Value::Object(mut map) => match map.remove("frames") {
            Some(Value::Array(frames)) => frames,
            _ => panic!("fixture has no frames"),
        },
        _ => panic!("unexpected fixture shape"),
    }
}

/// Markup of the parts, enough to assert on: tags with their class and
/// title, and text. Components render as `<component/>`.
fn markup(node: &Html) -> String {
    match node {
        VNode::VText(text) => text.text.to_string(),
        VNode::VTag(tag) => {
            let attribute = |name: &str| {
                tag.attributes
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| format!(" {name}=\"{value}\""))
                    .unwrap_or_default()
            };
            let children = tag
                .children()
                .map(|children| markup(&children.clone()))
                .unwrap_or_default();
            format!(
                "<{}{}{}>{}</{}>",
                tag.tag(),
                attribute("class"),
                attribute("title"),
                children,
                tag.tag()
            )
        }
        VNode::VList(children) => children.iter().map(markup).collect(),
        VNode::VComp(_) => "<component/>".into(),
        _ => String::new(),
    }
}

fn render(frames: impl IntoIterator<Item = Value>) -> Vec<String> {
    render_antigravity_turn_parts(frames, uuid::Uuid::nil())
        .iter()
        .map(markup)
        .collect()
}

/// The turn failure notice, not its details block.
const NOTICE: &str = "class=\"antigravity-failure\"";

fn count(parts: &[String], needle: &str) -> usize {
    parts.iter().map(|part| part.matches(needle).count()).sum()
}

fn tool_step(step: u64, kind: &str, state: &str, update: Value) -> Value {
    json!({
        "type": "antigravity_event", "event": "step_update",
        "trajectory_id": "main", "step_index": step, "step_kind": kind,
        "state": state, "source": "SOURCE_MODEL", "target": "TARGET_ENVIRONMENT",
        "is_main": true, "is_final": state != "STATE_ACTIVE", "text": "",
        "error_message": null, "update": update,
    })
}

fn completed(thinking_tokens: Option<i64>) -> Value {
    let mut frame = json!({
        "type": "antigravity_turn_completed", "model": "gemini-3-flash-preview",
        "stop_reason": "STOP_REASON_END_TURN", "is_error": false,
    });
    if let Some(tokens) = thinking_tokens {
        frame["thinking_tokens"] = json!(tokens);
    }
    frame
}

#[test]
fn thinking_folds_into_one_row_ahead_of_the_reply() {
    let parts = render(frames(THINKING_AND_REPLY));
    assert_eq!(parts.len(), 3, "{parts:#?}");
    assert!(parts[0].contains("thinking-run"), "{}", parts[0]);
    assert!(parts[0].contains("thinking completed"));
    assert!(parts[0].contains("Analyzing Available Tools"));
    assert!(parts[1].contains("antigravity-text"));
    assert!(parts[2].contains("antigravity-terminal"));
    // The step reports no count, and none is invented.
    assert_eq!(count(&parts, "message-count"), 0);
}

#[test]
fn live_thinking_before_any_reply_is_one_open_row() {
    let parts = render(frames(THINKING_AND_REPLY).into_iter().take(1));
    assert_eq!(parts.len(), 1, "{parts:#?}");
    assert!(parts[0].contains("thinking-run"));
    assert!(!parts[0].contains("thinking completed"));
}

#[test]
fn the_turn_count_shows_once_and_only_when_reported() {
    let mut turn = frames(THINKING_AND_REPLY);
    *turn.last_mut().unwrap() = completed(Some(302));
    let parts = render(turn.clone());
    assert_eq!(count(&parts, "~302 thinking tokens"), 1, "{parts:#?}");
    assert!(parts[0].contains("~302 thinking tokens"));

    // Two thinking rows in one turn still carry the count once.
    let mut second = turn[0].clone();
    second["step_index"] = json!(4);
    let mut twice = vec![
        turn[0].clone(),
        tool_step(
            2,
            "ListDirectory",
            "STATE_DONE",
            json!({"listDirectory": {"directoryPath": "/tmp"}}),
        ),
    ];
    twice.extend([second, completed(Some(302))]);
    assert_eq!(count(&render(twice), "~302 thinking tokens"), 1);

    // A turn with no visible thinking gets a count-only row; zero is no count.
    let tools_only = vec![
        tool_step(
            1,
            "ListDirectory",
            "STATE_DONE",
            json!({"listDirectory": {"directoryPath": "/tmp"}}),
        ),
        completed(Some(40)),
    ];
    assert_eq!(count(&render(tools_only), "~40 thinking tokens"), 1);
    *turn.last_mut().unwrap() = completed(Some(0));
    assert_eq!(count(&render(turn), "message-count"), 0);
}

#[test]
fn each_tool_call_is_one_compact_card_at_its_latest_state() {
    let parts = render(frames(TOOL_CALLS));
    assert_eq!(count(&parts, "antigravity-tool-details"), 4, "{parts:#?}");
    for (name, summary) in [
        ("List directory", "file:///tmp/agcapture"),
        ("View file", "file:///tmp/agcapture/data.txt"),
        ("Run command", "ls -la"),
        ("Edit file", "/tmp/project/main.rs"),
    ] {
        let card = parts
            .iter()
            .find(|part| part.contains(&format!(">{name}<")))
            .unwrap_or_else(|| panic!("no {name} card in {parts:#?}"));
        assert!(card.contains(summary), "{card}");
        assert!(card.contains("completed"), "{card}");
        assert!(!card.contains("running"), "{card}");
    }
    // The prompt echo is not a part; the reply sits between the calls.
    assert_eq!(count(&parts, "List the files in this directory"), 0);
    assert_eq!(count(&parts, "antigravity-text"), 1);
}

#[test]
fn a_live_tool_call_runs_until_its_result_and_stops_with_the_turn() {
    let active = tool_step(
        1,
        "ListDirectory",
        "STATE_ACTIVE",
        json!({"listDirectory": {"directoryPath": "/tmp"}}),
    );
    let parts = render([active.clone()]);
    assert_eq!(parts.len(), 1);
    assert!(
        parts[0].contains("codex-cmd-status running"),
        "{}",
        parts[0]
    );
    let parts = render([active, completed(None)]);
    assert!(parts[0].contains("no result"), "{}", parts[0]);
}

#[test]
fn a_failed_command_stays_on_its_card_with_the_error_visible_collapsed() {
    let failed = frames(ERRORS).remove(4);
    let parts = render([failed]);
    assert_eq!(parts.len(), 1, "{parts:#?}");
    let card = &parts[0];
    assert!(card.contains("antigravity-tool failed"), "{card}");
    assert!(card.contains("exit 1"));
    assert!(card.contains("cargo test --package missing"));
    // The error line is a sibling of the details, so it shows collapsed.
    let details_end = card.find("</details>").unwrap();
    let error_at = card.find("antigravity-tool-error").unwrap();
    assert!(error_at > details_end, "{card}");
    assert!(card.contains("command exited with status 1"));
    assert_eq!(count(&parts, NOTICE), 0);
}

#[test]
fn a_provider_error_turn_still_folds_into_one_notice() {
    let parts = render(frames(ERRORS).into_iter().take(4));
    assert_eq!(count(&parts, NOTICE), 1, "{parts:#?}");
    assert_eq!(count(&parts, "antigravity-tool"), 0);
    assert!(parts.iter().any(|part| part.contains("API key not valid")));
}

#[test]
fn a_command_without_an_exit_code_is_not_reported_as_success() {
    let parts = render([tool_step(
        5,
        "RunCommand",
        "STATE_DONE",
        json!({"runCommand": {"commandLine": "make"}}),
    )]);
    assert!(parts[0].contains("finished"), "{}", parts[0]);
    assert!(!parts[0].contains("completed"));
    let parts = render([tool_step(
        5,
        "RunCommand",
        "STATE_DONE",
        json!({"runCommand": {"commandLine": "make", "exitCode": 2}}),
    )]);
    assert!(parts[0].contains("exit 2"), "{}", parts[0]);
}

/// *Synthetic*: no live capture has a tool step go ACTIVE → ERROR. The
/// terminal update can be sparse (only identity and `errorMessage`, so it
/// classifies `Message`) or carry an error object (classified `Error`).
#[test]
fn an_active_tool_settles_into_one_failed_card_for_either_error_shape() {
    let active = tool_step(
        3,
        "ViewFile",
        "STATE_ACTIVE",
        json!({"viewFile": {"filePath": "/tmp/a.rs"}}),
    );
    let mut sparse = tool_step(3, "Message", "STATE_ERROR", json!({"state": "STATE_ERROR"}));
    sparse["error_message"] = json!("file not found");
    let mut classified = tool_step(
        3,
        "Error",
        "STATE_ERROR",
        json!({"error": {"errorMessage": "file not found"}}),
    );
    classified["error_message"] = json!("file not found");
    for terminal in [sparse, classified] {
        let parts = render([active.clone(), terminal, completed(None)]);
        assert_eq!(count(&parts, "antigravity-tool-details"), 1, "{parts:#?}");
        let card = parts
            .iter()
            .find(|part| part.contains("antigravity-tool"))
            .unwrap();
        assert!(
            card.contains(">View file<") && card.contains("/tmp/a.rs"),
            "{card}"
        );
        assert!(
            card.contains("failed") && card.contains("file not found"),
            "{card}"
        );
        assert!(
            !card.contains("running") && !card.contains("no result"),
            "{card}"
        );
        assert_eq!(count(&parts, NOTICE), 0, "{parts:#?}");
    }
}

/// *Synthetic*: an error whose raw update names no step index is written by
/// the adapter as step zero. It must not merge into the turn's real step-zero
/// call; it is the turn's failure, shown on the notice.
#[test]
fn an_error_without_a_step_index_is_not_merged_into_step_zero() {
    let call = tool_step(
        0,
        "RunCommand",
        "STATE_DONE",
        json!({"runCommand": {"commandLine": "cargo test", "exitCode": 0}}),
    );
    let mut index_missing = tool_step(0, "Message", "STATE_ERROR", json!({}));
    index_missing["update"] = json!({"trajectoryId": "main", "state": "STATE_ERROR",
        "errorMessage": "quota exceeded"});
    index_missing["error_message"] = json!("quota exceeded");
    let mut both_missing = index_missing.clone();
    both_missing["trajectory_id"] = json!("");
    both_missing["update"] = json!({"state": "STATE_ERROR", "errorMessage": "quota exceeded"});
    let mut failed = completed(None);
    failed["is_error"] = json!(true);
    failed["stop_reason"] = json!("step_error");
    for error in [index_missing, both_missing] {
        let parts = render([call.clone(), error.clone(), failed.clone()]);
        let card = parts
            .iter()
            .find(|part| part.contains("antigravity-tool"))
            .unwrap();
        assert!(
            card.contains("exit 0") || card.contains("completed"),
            "{card}"
        );
        assert!(
            !card.contains("failed") && !card.contains("quota"),
            "{card}"
        );
        assert_eq!(count(&parts, NOTICE), 1, "{error}\n{parts:#?}");
        assert!(
            parts
                .iter()
                .any(|part| part.contains(NOTICE) && part.contains("quota exceeded")),
            "{parts:#?}"
        );
    }
}

/// A payload-bearing step classified `Error` without an earlier snapshot is
/// still a tool card, not a turn notice.
#[test]
fn an_error_classified_tool_payload_renders_as_its_tool() {
    let mut step = tool_step(
        9,
        "Error",
        "STATE_ERROR",
        json!({"runCommand": {"commandLine": "false", "exitCode": 1}, "error": {"errorMessage": "boom"}}),
    );
    step["error_message"] = json!("boom");
    let parts = render([step]);
    assert!(parts[0].contains(">Run command<"), "{}", parts[0]);
    assert_eq!(count(&parts, NOTICE), 0);
}

#[test]
fn a_sparse_final_snapshot_does_not_unset_known_fields() {
    let done = tool_step(
        1,
        "ListDirectory",
        "STATE_DONE",
        json!({"listDirectory": {
        "directoryPath": "/tmp", "results": [{"name": "data.txt"}]}}),
    );
    let mut sparse = tool_step(
        1,
        "Message",
        "STATE_UNSPECIFIED",
        json!({"listDirectory": {"results": []}}),
    );
    sparse["target"] = json!("TARGET_UNSPECIFIED");
    sparse["is_final"] = json!(false);
    let merged = coalesce_steps([done, sparse]);
    assert_eq!(merged.len(), 1);
    assert_eq!(text(&merged[0], "state"), Some("STATE_DONE"));
    assert_eq!(text(&merged[0], "target"), Some("TARGET_ENVIRONMENT"));
    assert_eq!(text(&merged[0], "step_kind"), Some("ListDirectory"));
    assert_eq!(merged[0]["is_final"], true);
    assert_eq!(
        merged[0]["update"]["listDirectory"]["results"][0]["name"],
        "data.txt"
    );
}

/// An archived reload replays several turns in one group; each turn keeps its
/// own calls even when the harness reuses step indexes.
#[test]
fn an_archived_reload_keeps_turns_and_calls_distinct() {
    let turn = frames(TOOL_CALLS);
    let parts = render(turn.iter().cloned().chain(turn.iter().cloned()));
    assert_eq!(count(&parts, "antigravity-tool-details"), 8, "{parts:#?}");
    assert_eq!(count(&parts, "antigravity-terminal"), 2);
    let failed = frames(ERRORS);
    let parts = render(failed.iter().cloned().chain(turn.iter().cloned()));
    assert_eq!(count(&parts, NOTICE), 1, "{parts:#?}");
    assert_eq!(count(&parts, "antigravity-tool failed"), 1);
}

/// The adapter no longer fails a turn for a tool error or a subagent error,
/// so a recovered turn shows the failed call on its card, the reply, and no
/// turn-failed notice. The subagent's error stays visible, as a non-fatal one.
#[test]
fn a_recovered_tool_failure_is_not_a_failed_turn() {
    let parts = render(frames(RECOVERED));
    assert_eq!(count(&parts, "antigravity-tool-details"), 1, "{parts:#?}");
    assert_eq!(count(&parts, "antigravity-tool failed"), 1);
    assert_eq!(count(&parts, "exit 101"), 1);
    assert_eq!(count(&parts, "codex-cmd-status running"), 0);
    assert_eq!(count(&parts, "Antigravity turn failed"), 0, "{parts:#?}");
    assert_eq!(count(&parts, "Antigravity error"), 1);
    assert_eq!(count(&parts, "context budget exhausted"), 1);
    assert_eq!(count(&parts, "antigravity-text"), 1);
    assert!(parts.last().unwrap().contains("STOP_REASON_END_TURN"));
}

#[test]
fn a_single_thinking_frame_renders_its_thinking_row() {
    let first = frames(THINKING_AND_REPLY).remove(0);
    let part =
        render_antigravity_frame_content(&first, uuid::Uuid::nil()).map(|html| markup(&html));
    assert!(part.is_some_and(|part| part.contains("thinking-run")));
}

#[test]
fn consecutive_file_actions_fold_but_failures_and_live_work_stand_alone() {
    let steps = [
        ("ViewFile", "STATE_DONE"),
        ("SearchDirectory", "STATE_DONE"),
        ("EditFile", "STATE_DONE"),
        ("EditFile", "STATE_ERROR"),
        ("ViewFile", "STATE_DONE"),
        ("ViewFile", "STATE_ACTIVE"),
    ];
    let parts = render(
        steps
            .into_iter()
            .enumerate()
            .map(|(i, (kind, state))| tool_step(i as u64, kind, state, json!({}))),
    );
    assert_eq!(parts.len(), 4);
    assert!(parts[0].contains("1 read · 1 search · 1 edit"));
    assert_eq!(count(&parts, "antigravity-tool-details"), 6);
    assert!(parts[1].contains("failed"));
    assert!(parts[3].contains("running"));
}
