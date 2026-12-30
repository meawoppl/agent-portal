use super::*;
fn rules(secret: &str) -> Redactor {
    Redactor::build(1, vec![(Uuid::new_v4(), SecretValue(secret.into()), None)]).unwrap()
}
#[test]
fn short_value_preserves_generated_protocol_identity_but_masks_text() {
    let rules = rules("a");
    let mut frame = serde_json::json!({"type":"assistant","uuid":"a-generated-id","session_id":"a-session","model":"claude","status":"active","created_at":"2026-11-10T00:00:00Z","message":{"role":"assistant","content":[{"type":"text","text":"a"}]}});
    let before = frame.clone();
    rules.redact_agent_json(&mut frame);
    for key in [
        "type",
        "uuid",
        "session_id",
        "model",
        "status",
        "created_at",
    ] {
        assert_eq!(frame[key], before[key]);
    }
    assert_eq!(frame["message"]["role"], "assistant");
    assert_eq!(frame["message"]["content"][0]["type"], "text");
    assert_eq!(frame["message"]["content"][0]["text"], MASK);
}
#[test]
fn typed_stream_delta_fragments_are_withheld_until_complete_snapshot() {
    let rules = rules("secret");
    for fragment in ["sec", "ret"] {
        let mut frame = serde_json::json!({"type":"stream_event","session_id":"session","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":fragment}}});
        rules.redact_agent_json(&mut frame);
        assert_eq!(frame["event"]["delta"]["text"], MASK);
        assert_eq!(frame["event"]["delta"]["type"], "text_delta");
        assert_eq!(frame["event"]["index"], 1);
    }
    let mut completed = serde_json::json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"safe secret"}]}});
    rules.redact_agent_json(&mut completed);
    assert_eq!(
        completed["message"]["content"][0]["text"],
        format!("safe {MASK}")
    );
}
#[test]
fn untrusted_input_and_result_keep_full_semantic_key_and_scalar_redaction() {
    let rules = rules("a");
    let mut frame = serde_json::json!({"type":"tool_use","id":"a-public","input":{"a":"a","id":"a"},"result":{"a":"a","id":"a"}});
    rules.redact_agent_json(&mut frame);
    assert_eq!(frame["id"], "a-public");
    for key in ["input", "result"] {
        assert!(frame[key].get("a").is_none());
        assert_eq!(frame[key][MASK], MASK);
        assert_eq!(frame[key]["id"], MASK);
    }
    let numeric = super::typed_envelope_tests::rules("1");
    let mut frame =
        serde_json::json!({"type":"tool_result","seq":1,"count":1,"result":1,"input":true});
    numeric.redact_agent_json(&mut frame);
    assert_eq!(frame["seq"], 1);
    assert_eq!(frame["count"], 1);
    assert_eq!(frame["result"], MASK);
    assert_eq!(frame["input"], true);
}
