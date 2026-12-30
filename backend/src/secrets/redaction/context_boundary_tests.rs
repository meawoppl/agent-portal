use super::*;
fn rules(secret: &str) -> Redactor {
    Redactor::build(1, vec![(Uuid::new_v4(), SecretValue(secret.into()), None)]).unwrap()
}
#[test]
fn unknown_frames_and_json_text_never_promote_type_or_id_to_trusted_metadata() {
    let rules = rules("REGISTERED_SECRET");
    for text in [
        r#"{"type":"REGISTERED_SECRET","id":"REGISTERED_SECRET"}"#,
        r#"{"type":"assistant","id":"REGISTERED_SECRET"}"#,
    ] {
        let mut native: serde_json::Value = serde_json::from_str(text).unwrap();
        rules.redact_agent_json(&mut native);
        assert!(!native.to_string().contains("REGISTERED_SECRET"));
        assert!(!rules
            .redact_agent_content(text)
            .contains("REGISTERED_SECRET"));
    }
    // Even a fully protocol-shaped string is still user/tool text here.
    let text = r#"{"type":"assistant","id":"REGISTERED_SECRET","message":{"role":"assistant","content":[]}}"#;
    let mut frame = serde_json::json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":text}]},"extension":{"type":"REGISTERED_SECRET","id":"REGISTERED_SECRET"},"meta":{"type":"REGISTERED_SECRET","id":"REGISTERED_SECRET"},"usage":{"type":"REGISTERED_SECRET","id":"REGISTERED_SECRET"}});
    rules.redact_agent_json(&mut frame);
    assert!(!frame.to_string().contains("REGISTERED_SECRET"));
    let mut tool = serde_json::json!({"type":"tool_use","id":"generated","name":"Bash","input":{"type":"REGISTERED_SECRET","id":"REGISTERED_SECRET"}});
    rules.redact_agent_json(&mut tool);
    assert_eq!(tool["name"], "Bash");
    assert!(!tool.to_string().contains("REGISTERED_SECRET"));
}
/// A document shown with `agent-portal show <file>.md` is stored through
/// `insert_message`, which redacts the serialized portal message. A saved
/// value in the Markdown or title must be masked, and the stored row must
/// still decode as the typed document card.
#[test]
fn shown_document_is_redacted_and_still_decodes_as_a_document_card() {
    let rules = rules("REGISTERED_SECRET");
    let portal = shared::PortalMessage::with_content(vec![shared::PortalContent::Document {
        markdown: "# Deploy\n\nToken: `REGISTERED_SECRET`\n".into(),
        file_path: Some("deploy.md".into()),
        file_size: 38,
        title: Some("Uses REGISTERED_SECRET".into()),
        collapsed: true,
    }]);
    let stored = rules.redact_agent_content(&portal.to_json().to_string());
    assert!(!stored.contains("REGISTERED_SECRET"), "{stored}");
    let decoded: shared::PortalMessage = serde_json::from_str(&stored).unwrap();
    match decoded.content.as_slice() {
        [shared::PortalContent::Document {
            markdown,
            file_path,
            file_size,
            title,
            collapsed,
        }] => {
            assert!(markdown.starts_with("# Deploy"), "{markdown}");
            assert!(markdown.contains(MASK), "{markdown}");
            assert_eq!(file_path.as_deref(), Some("deploy.md"));
            assert_eq!(*file_size, 38);
            assert!(title.as_deref().is_some_and(|t| t.contains(MASK)));
            assert!(*collapsed);
        }
        other => panic!("expected one document card, got {other:?}"),
    }
}
#[test]
fn known_claude_tool_and_sdk_validated_muse_payload_preserve_short_value_ids() {
    let rules = rules("a");
    let mut claude = serde_json::json!({"type":"assistant","uuid":"a-message","parent_tool_use_id":"a-parent","session_id":"a-session","message":{"role":"assistant","id":"a-api","content":[{"type":"tool_use","id":"a-tool","name":"Bash","input":{"command":"a"}}]}});
    rules.redact_agent_json(&mut claude);
    assert_eq!(claude["uuid"], "a-message");
    assert_eq!(claude["parent_tool_use_id"], "a-parent");
    assert_eq!(claude["message"]["id"], "a-api");
    assert_eq!(claude["message"]["content"][0]["name"], "Bash");
    assert_eq!(
        claude["message"]["content"][0]["input"]["comm[secret redacted]nd"],
        MASK
    );
    let mut muse = serde_json::json!({"type":"muse_record","payload_type":"task.lifecycle.proposed","stream_id":"a-stream","record_id":"a-record","payload":{"kind":"task.lifecycle","command_id":"a-command","run_stream":{"kind":"run","id":"a-run"},"task_id":"a-task","task_stream":{"kind":"task","id":"a-task-stream"},"event":{"kind":"proposed","task_id":"a-task","task_kind":"tool.command"}}});
    rules.redact_agent_json(&mut muse);
    assert_eq!(muse["payload_type"], "task.lifecycle.proposed");
    assert_eq!(muse["payload"]["task_id"], "a-task");
    assert_eq!(muse["payload"]["event"]["kind"], "proposed");
    assert_eq!(muse["payload"]["event"]["task_kind"], "tool.command");
}
#[test]
fn projected_muse_and_antigravity_deltas_do_not_leave_reconstructable_fragments() {
    let rules = rules("secret");
    for fragment in ["sec", "ret"] {
        let mut muse = serde_json::json!({"type":"muse_record","payload_type":"run.output.delta","stream_id":"s","record_id":"r","payload":{"kind":"run.output.delta","command_id":"c","run_stream":{"kind":"run","id":"run"},"text":fragment}});
        rules.redact_agent_json(&mut muse);
        assert_eq!(muse["payload"]["text"], MASK);
        let mut antigravity = serde_json::json!({"type":"antigravity_event","trajectory_id":"generated","text_delta":fragment,"text":"safe"});
        rules.redact_agent_json(&mut antigravity);
        assert_eq!(antigravity["text_delta"], MASK);
    }
}
#[test]
fn overbudget_terminal_data_preserves_lifecycle_and_transport_batches_budget_each_record() {
    let rules = rules("secret");
    let many = serde_json::Value::Array(
        (0..MAX_JSON_NODES + 1)
            .map(|_| serde_json::json!(0))
            .collect(),
    );
    let mut terminal = serde_json::json!({"type":"result","subtype":"success","session_id":"generated","result":many});
    rules.redact_agent_json(&mut terminal);
    assert_eq!(terminal["type"], "result");
    assert_eq!(terminal["subtype"], "success");
    assert_eq!(terminal["result"], MASK);
    let entries:Vec<_>=(0..128).map(|_|serde_json::json!({"content":{"type":"assistant","session_id":"s","message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash","id":"tool","input":{"items":vec!["safe";300],"token":"secret"}}]}},"meta":{"created_at":"2026-11-10T00:00:00Z"}})).collect();
    let mut batch = serde_json::json!({"type":"HistoryBatch","entries":entries,"last_created_at":"2026-11-10T00:00:00Z"});
    assert!(!value_budget(&batch, &mut 0, 0));
    rules.redact_transport_json(&mut batch);
    assert_eq!(batch["type"], "HistoryBatch");
    assert_eq!(batch["entries"].as_array().unwrap().len(), 128);
    assert_eq!(batch["last_created_at"], "2026-11-10T00:00:00Z");
    assert!(!batch.to_string().contains("\"secret\""));
    assert!(serde_json::from_value::<shared::ServerToClient>(batch).is_ok());
}
#[test]
fn long_value_build_uses_bounded_nfa_instead_of_auto_dfa() {
    let secret = "x".repeat(65_536);
    let started = std::time::Instant::now();
    let rules = rules(&secret);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "64KiB matcher construction must stay bounded"
    );
    assert_eq!(rules.redact_str(&secret), MASK);
    assert!(rules.contains_bytes(secret.as_bytes()));
}
