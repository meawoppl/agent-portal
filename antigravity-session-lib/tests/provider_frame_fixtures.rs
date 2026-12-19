//! Cross-checks the shared Antigravity transcript frame fixtures against
//! `antigravity-codes` (`StepUpdate`, `OutputEvent`, `StepAssembler`) so
//! decode -> re-encode is proven `Value`-equal and Portal's step envelope
//! metadata matches the live harness assembler.

use antigravity_codes::protocol::{OutputEvent, OutputEventEvent, StepUpdate};
use antigravity_codes::steps::StepAssembler;
use serde_json::Value;
use std::path::PathBuf;

fn fixture_json(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../shared/tests/fixtures/provider_frames/antigravity")
        .join(name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON in {name}: {e}"))
}

fn assert_step_update_roundtrip(frame: &Value, context: &str) {
    assert_eq!(frame["type"], "antigravity_event");
    assert_eq!(frame["event"], "step_update");
    let raw_update = &frame["update"];
    let decoded: StepUpdate = serde_json::from_value(raw_update.clone())
        .unwrap_or_else(|e| panic!("failed to decode StepUpdate ({context}): {e}"));
    let reencoded = serde_json::to_value(&decoded)
        .unwrap_or_else(|e| panic!("failed to re-encode StepUpdate ({context}): {e}"));
    assert_eq!(
        reencoded, *raw_update,
        "StepUpdate decode -> re-encode not Value-equal ({context})"
    );
}

#[test]
fn antigravity_step_and_usage_fixtures_round_trip_value_equal_through_sdk() {
    let thinking = fixture_json("thinking_and_reply.json");
    let mut thinking_assembler = StepAssembler::default();
    for (idx, frame) in thinking["frames"]
        .as_array()
        .expect("thinking frames")
        .iter()
        .enumerate()
    {
        if frame["event"] == "step_update" {
            assert_step_update_roundtrip(frame, &format!("thinking_and_reply[{idx}]"));
            let update: StepUpdate =
                serde_json::from_value(frame["update"].clone()).expect("StepUpdate");
            let step = thinking_assembler.ingest(update);
            assert_eq!(format!("{:?}", step.kind), frame["step_kind"]);
            assert_eq!(step.state.as_str(), frame["state"]);
            assert_eq!(step.source.as_str(), frame["source"]);
            assert_eq!(step.target.as_str(), frame["target"]);
            assert_eq!(step.thinking, frame["thinking"].as_str().unwrap());
            assert_eq!(step.text, frame["text"].as_str().unwrap());
        }
    }

    let tools = fixture_json("tool_calls_and_results.json");
    let mut tools_assembler = StepAssembler::default();
    for (idx, frame) in tools.as_array().expect("tools array").iter().enumerate() {
        if frame["event"] == "step_update" {
            assert_step_update_roundtrip(frame, &format!("tool_calls_and_results[{idx}]"));
            let update: StepUpdate =
                serde_json::from_value(frame["update"].clone()).expect("StepUpdate");
            let step = tools_assembler.ingest(update);
            assert_eq!(step.state.as_str(), frame["state"]);
            assert_eq!(step.is_final(), frame["is_final"].as_bool().unwrap());
            if frame["update"].get("source").is_some() {
                assert_eq!(format!("{:?}", step.kind), frame["step_kind"]);
            }
        }
    }

    let errors = fixture_json("errors.json");
    let mut errors_assembler = StepAssembler::default();
    for (idx, frame) in errors.as_array().expect("errors array").iter().enumerate() {
        if frame["event"] == "step_update" {
            assert_step_update_roundtrip(frame, &format!("errors[{idx}]"));
            let update: StepUpdate =
                serde_json::from_value(frame["update"].clone()).expect("StepUpdate");
            let step = errors_assembler.ingest(update);
            assert_eq!(format!("{:?}", step.kind), frame["step_kind"]);
            assert_eq!(step.state.as_str(), frame["state"]);
            assert_eq!(
                step.error_message.as_deref(),
                frame["error_message"].as_str()
            );
        }
    }

    let usage = fixture_json("usage.json");
    for (idx, raw) in usage["raw_usage_updates"]
        .as_array()
        .expect("raw_usage_updates")
        .iter()
        .enumerate()
    {
        let decoded: OutputEvent = serde_json::from_value(raw.clone())
            .unwrap_or_else(|e| panic!("failed to decode usage OutputEvent[{idx}]: {e}"));
        let reencoded = serde_json::to_value(&decoded).expect("re-encode OutputEvent");
        assert_eq!(
            reencoded, *raw,
            "usage OutputEvent[{idx}] decode -> re-encode not Value-equal"
        );
        assert!(matches!(
            decoded.into_event(),
            Some(OutputEventEvent::UsageUpdate(_))
        ));
    }
}
