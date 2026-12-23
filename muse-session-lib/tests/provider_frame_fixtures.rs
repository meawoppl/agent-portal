//! Cross-checks the shared Muse transcript frame fixtures against `muse-codes`
//! and `MuseClassifier` so decode -> re-encode is proven `Value`-equal and the
//! Portal wire envelope stays faithful to the live adapter.

use muse_codes::{CommandResult, MusePayload, MuseRecord};
use muse_session_lib::classifier::MuseClassifier;
use serde_json::Value;
use session_lib::adapter::{AgentOutput, AgentOutputClassifier};
use std::path::PathBuf;

fn fixture_json(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../shared/tests/fixtures/provider_frames/muse")
        .join(name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON in {name}: {e}"))
}

fn assert_muse_record_value_roundtrip(frame: &Value) {
    assert_eq!(frame["type"], "muse_record");
    let payload_type = frame["payload_type"]
        .as_str()
        .unwrap_or_else(|| panic!("missing payload_type in {frame}"));
    let payload = frame["payload"].clone();
    let parsed = MusePayload::from_parts(payload_type, payload.clone())
        .unwrap_or_else(|e| panic!("muse-codes failed to decode {payload_type}: {e}"));
    let reencoded = match &parsed {
        MusePayload::CommandAccepted(v) => serde_json::to_value(v),
        MusePayload::TurnInputUser(v) => serde_json::to_value(v),
        MusePayload::SessionRunLinked(v) => serde_json::to_value(v),
        MusePayload::ModelConfigured(v) => serde_json::to_value(v),
        MusePayload::RunStarted(v) => serde_json::to_value(v),
        MusePayload::RunOutputDelta(v) => serde_json::to_value(v),
        MusePayload::RunUsage(v) => serde_json::to_value(v),
        MusePayload::RunTerminal(v) => serde_json::to_value(v),
        MusePayload::TaskStreamLinked(v) => serde_json::to_value(v),
        MusePayload::TaskLifecycle(v) => serde_json::to_value(v),
        MusePayload::ToolResult(v) => serde_json::to_value(v),
        MusePayload::Unknown { .. } => {
            panic!("fixture payload_type {payload_type} decoded as Unknown")
        }
    }
    .unwrap_or_else(|e| panic!("failed to re-encode {payload_type}: {e}"));
    assert_eq!(
        reencoded, payload,
        "MusePayload decode -> re-encode not Value-equal for {payload_type}"
    );
}

#[test]
fn muse_fixture_payloads_round_trip_value_equal_through_sdk() {
    for file in [
        "tool_call_lifecycle.json",
        "tool_results.json",
        "errors.json",
    ] {
        for frame in fixture_json(file).as_array().expect("frame array") {
            if frame["type"] == "muse_record" {
                assert_muse_record_value_roundtrip(frame);
            }
        }
    }

    let status = fixture_json("thinking_and_status.json");
    for frame in status["records"].as_array().expect("status records") {
        assert_muse_record_value_roundtrip(frame);
    }

    let results = fixture_json("tool_results.json");
    let bash_ok = results
        .as_array()
        .unwrap()
        .iter()
        .find(|f| {
            f["payload"]["correlation_facts"]["tool_name"] == "bash"
                && f["payload"]["correlation_facts"]["outcome"] == "success"
        })
        .expect("bash success fixture");
    let raw_cmd_text = bash_ok["payload"]["text"].as_str().expect("bash text");
    let raw_cmd_val: Value = serde_json::from_str(raw_cmd_text).expect("bash JSON text");
    let decoded_cmd: CommandResult =
        serde_json::from_value(raw_cmd_val.clone()).expect("decode CommandResult");
    assert_eq!(
        serde_json::to_value(&decoded_cmd).expect("re-encode CommandResult"),
        raw_cmd_val,
        "CommandResult decode -> re-encode not Value-equal"
    );

    let usage = fixture_json("usage_and_terminal.json");
    // Muse 1.5.4 sends explicit null even when older journals omit children.
    let legacy = &usage["raw_run_usage"];
    let mut current = legacy.clone();
    current["payload"]["children"] = Value::Null;
    for frame in [legacy, &current] {
        let record: MuseRecord =
            serde_json::from_value(frame.clone()).expect("decode raw run.usage");
        assert_eq!(serde_json::to_value(&record).unwrap(), *frame);
        let MusePayload::RunUsage(snapshot) = record.typed_payload().expect("typed run.usage")
        else {
            panic!("expected run.usage");
        };
        assert_eq!(serde_json::to_value(snapshot).unwrap(), frame["payload"]);
    }
    assert_muse_record_value_roundtrip(&usage["terminal_with_counts"]);
}

#[test]
fn muse_classifier_reproduces_live_preview_and_terminal_telemetry_fixtures() {
    let status = fixture_json("thinking_and_status.json");
    let mut classifier = MuseClassifier::default();
    let mut last_preview = None;
    for raw in status["raw_output_deltas"].as_array().expect("deltas") {
        let record: MuseRecord = serde_json::from_value(raw.clone()).expect("delta MuseRecord");
        for out in classifier.classify(record) {
            if let AgentOutput::Ephemeral(v) = out {
                last_preview = Some(v);
            }
        }
    }
    assert_eq!(
        last_preview.expect("emitted muse_reply LivePreview"),
        status["live_preview"]
    );

    let usage = fixture_json("usage_and_terminal.json");
    let mut classifier = MuseClassifier::default();
    let raw_usage: MuseRecord =
        serde_json::from_value(usage["raw_run_usage"].clone()).expect("run.usage record");
    assert!(matches!(
        classifier.classify(raw_usage).as_slice(),
        [AgentOutput::Noop]
    ));

    let terminal_fixture = &usage["terminal_with_counts"];
    let terminal_record: MuseRecord = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "id": terminal_fixture["record_id"],
        "stream": {"kind": "session", "id": terminal_fixture["stream_id"]},
        "sequence": terminal_fixture["sequence"],
        "recorded_at": terminal_fixture["recorded_at"],
        "record_type": terminal_fixture["record_type"],
        "durability": terminal_fixture["durability"],
        "causation_id": terminal_fixture["causation_id"],
        "payload_type": terminal_fixture["payload_type"],
        "payload_schema_version": 1,
        "payload": terminal_fixture["payload"],
    }))
    .expect("terminal MuseRecord");
    let emitted = classifier.classify(terminal_record);
    assert_eq!(
        emitted.first(),
        Some(&AgentOutput::Visible(terminal_fixture.clone())),
        "MuseClassifier terminal wire event must match fixture Value-equal"
    );
}
