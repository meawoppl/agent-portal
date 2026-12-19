//! Validates the committed Muse and Antigravity transcript frame fixtures
//! under `shared/tests/fixtures/provider_frames/`.
//!
//! These goldens are intentionally SDK-independent in `shared`: they verify
//! that Portal's wire-level types (`MuseTerminalTelemetry`, `LivePreview`,
//! `TurnMetrics`) decode and re-encode `Value`-equal, and that all required
//! transcript categories (tool calls, tool results, errors, thinking/status,
//! usage) are represented for both providers.

use serde_json::Value;
use shared::api::TurnMetrics;
use shared::live_preview::{LivePreview, LivePreviewKind};
use shared::{AgentType, MuseTerminalTelemetry};
use std::path::PathBuf;

fn fixture_json(rel: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/provider_frames")
        .join(rel);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    let value: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
    let reencoded = serde_json::to_string(&value)
        .unwrap_or_else(|e| panic!("failed to re-serialize {rel}: {e}"));
    let reparsed: Value = serde_json::from_str(&reencoded)
        .unwrap_or_else(|e| panic!("failed to re-parse {rel}: {e}"));
    assert_eq!(value, reparsed, "JSON Value round-trip mismatch for {rel}");
    value
}

#[test]
fn muse_fixtures_cover_tools_results_errors_status_and_usage() {
    let lifecycle = fixture_json("muse/tool_call_lifecycle.json");
    let lifecycle = lifecycle.as_array().expect("muse lifecycle array");
    let payload_types: Vec<&str> = lifecycle
        .iter()
        .map(|f| {
            assert_eq!(f["type"], "muse_record");
            f["payload_type"].as_str().expect("payload_type")
        })
        .collect();
    for required in [
        "task.stream.linked",
        "task.lifecycle.proposed",
        "task.lifecycle.side_effect_intent",
        "task.lifecycle.started",
        "task.lifecycle.output",
        "task.lifecycle.completed",
    ] {
        assert!(
            payload_types.contains(&required),
            "muse lifecycle fixture missing {required}"
        );
    }

    let results = fixture_json("muse/tool_results.json");
    let results = results.as_array().expect("muse results array");
    let tools: Vec<(&str, &str)> = results
        .iter()
        .map(|f| {
            assert_eq!(f["type"], "muse_record");
            assert_eq!(f["payload_type"], "tool.result");
            (
                f["payload"]["correlation_facts"]["tool_name"]
                    .as_str()
                    .expect("tool_name"),
                f["payload"]["correlation_facts"]["outcome"]
                    .as_str()
                    .expect("outcome"),
            )
        })
        .collect();
    assert!(tools.contains(&("write_file", "success")));
    assert!(tools.contains(&("read_file", "success")));
    assert!(tools.contains(&("bash", "success")));
    assert!(tools.contains(&("bash", "failure")));

    let errors = fixture_json("muse/errors.json");
    let errors = errors.as_array().expect("muse errors array");
    assert!(errors
        .iter()
        .any(|f| f["payload_type"] == "task.lifecycle.failed"));
    assert!(errors
        .iter()
        .any(|f| f["payload_type"] == "task.lifecycle.rejected"));
    assert!(errors
        .iter()
        .any(|f| f["payload_type"] == "task.lifecycle.cancelled"));
    assert!(errors
        .iter()
        .any(|f| f["payload_type"] == "run.terminal.failed"));
    assert!(errors.iter().any(|f| f["type"] == "muse_decode_error"));

    let status = fixture_json("muse/thinking_and_status.json");
    assert!(status["records"]
        .as_array()
        .expect("records")
        .iter()
        .any(|f| f["payload_type"] == "task.lifecycle.status"));
    let preview_val = &status["live_preview"];
    let preview = LivePreview::from_payload(preview_val).expect("valid muse LivePreview");
    assert_eq!(preview.key.kind, LivePreviewKind::MuseReply);
    assert_eq!(preview.into_payload(), *preview_val);

    let usage = fixture_json("muse/usage_and_terminal.json");
    assert_eq!(usage["raw_run_usage"]["payload_type"], "run.usage");
    assert!(
        usage["raw_run_usage"]["payload"]["models"][0]["reasoning_tokens"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "muse usage fixture should exercise non-zero reasoning_tokens"
    );
    let terminal = &usage["terminal_with_counts"];
    let telemetry: MuseTerminalTelemetry =
        serde_json::from_value(terminal.clone()).expect("decode MuseTerminalTelemetry");
    let counts = telemetry.muse_call_counts.expect("muse_call_counts");
    assert_eq!(counts.calls, 1);
    assert_eq!(counts.completed_calls, 1);
    assert_eq!(
        serde_json::to_value(counts).unwrap(),
        terminal["muse_call_counts"]
    );

    let metrics_val = &usage["turn_metrics"];
    let metrics: TurnMetrics =
        serde_json::from_value(metrics_val.clone()).expect("decode muse TurnMetrics");
    assert_eq!(metrics.agent_type, AgentType::Muse);
    assert_eq!(metrics.thinking_tokens, 312);
    assert_eq!(serde_json::to_value(&metrics).unwrap(), *metrics_val);
}

#[test]
fn antigravity_fixtures_cover_thinking_tools_results_errors_and_usage() {
    let thinking = fixture_json("antigravity/thinking_and_reply.json");
    let frames = thinking["frames"]
        .as_array()
        .expect("antigravity thinking frames");
    assert!(frames.iter().any(|f| {
        f["type"] == "antigravity_event"
            && f["event"] == "step_update"
            && !f["thinking"].as_str().unwrap_or("").is_empty()
            && !f["update"]["thinkingDelta"]
                .as_str()
                .unwrap_or("")
                .is_empty()
    }));
    assert!(frames.iter().any(|f| {
        f["type"] == "antigravity_event"
            && f["state"] == "STATE_DONE"
            && !f["thinking"].as_str().unwrap_or("").is_empty()
            && !f["text"].as_str().unwrap_or("").is_empty()
    }));
    assert!(frames
        .iter()
        .any(|f| f["type"] == "antigravity_turn_completed" && f["is_error"] == false));
    let preview_val = &thinking["live_preview"];
    let preview = LivePreview::from_payload(preview_val).expect("valid antigravity LivePreview");
    assert_eq!(preview.key.kind, LivePreviewKind::AntigravityReply);
    assert_eq!(preview.into_payload(), *preview_val);

    let tools = fixture_json("antigravity/tool_calls_and_results.json");
    let tools = tools.as_array().expect("antigravity tools array");
    for kind in ["ListDirectory", "ViewFile", "RunCommand", "EditFile"] {
        assert!(
            tools.iter().any(|f| f["step_kind"] == kind),
            "antigravity tools fixture missing {kind}"
        );
    }
    assert!(
        tools.iter().any(|f| {
            f["step_kind"] == "ListDirectory"
                && f["update"]["listDirectory"]["results"]
                    .as_array()
                    .is_some_and(|r| !r.is_empty())
        }),
        "antigravity tools fixture should include ListDirectory results"
    );
    assert!(
        tools.iter().any(|f| {
            f["step_kind"] == "RunCommand"
                && f["update"]["runCommand"]["combinedOutput"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
        }),
        "antigravity tools fixture should include RunCommand output"
    );
    assert!(
        tools.iter().any(|f| {
            f["step_index"] == 6
                && f["step_kind"] == "Message"
                && f["state"] == "STATE_DONE"
                && f["update"].get("editFile").is_none()
        }),
        "antigravity tools fixture should include sparse STATE_DONE coalescing snapshot"
    );

    let errors = fixture_json("antigravity/errors.json");
    let errors = errors.as_array().expect("antigravity errors array");
    assert!(errors
        .iter()
        .any(|f| f["event"] == "step_update" && f["step_kind"] == "Error"));
    assert!(errors.iter().any(|f| {
        f["event"] == "trajectory_state_update"
            && f["error"].as_str().is_some_and(|e| e.contains("Error 400"))
    }));
    assert!(errors
        .iter()
        .any(|f| f["type"] == "antigravity_turn_completed" && f["is_error"] == true));
    assert!(errors
        .iter()
        .any(|f| { f["step_kind"] == "RunCommand" && f["update"]["runCommand"]["exitCode"] == 1 }));

    let usage = fixture_json("antigravity/usage.json");
    let raw_updates = usage["raw_usage_updates"]
        .as_array()
        .expect("raw_usage_updates");
    assert_eq!(raw_updates.len(), 2);
    assert!(raw_updates
        .iter()
        .all(|u| u["usageUpdate"]["total"]["thoughtsTokenCount"].is_string()));
    let metrics_val = &usage["turn_metrics"];
    let metrics: TurnMetrics =
        serde_json::from_value(metrics_val.clone()).expect("decode antigravity TurnMetrics");
    assert_eq!(metrics.agent_type, AgentType::Antigravity);
    assert_eq!(metrics.thinking_tokens, 302);
    assert_eq!(metrics.tool_call_count, 2);
    assert_eq!(serde_json::to_value(&metrics).unwrap(), *metrics_val);
}
