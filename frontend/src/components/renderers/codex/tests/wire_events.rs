//! `CodexEvent` deserialization: item-lifecycle composition, terminal-event
//! detection, and the turn-level / streaming-delta variants.

use super::super::events::CodexUsage;
use super::super::{codex_event_item_id, CodexEvent, CodexItem};
use crate::components::renderers::agent_frame::{AgentFrameKind, AgentFrameRegistry};
use crate::components::renderers::codex::app_view::ThreadItemPayload as AppServerThreadItem;
use crate::components::renderers::codex::exec_view::{PatchChangeKind, ThreadItem};

// --- CodexEvent ↔ ThreadItem composition ---

#[test]
fn event_item_completed_with_camel_case_item() {
    let json =
        r#"{"type":"item.completed","item":{"type":"agentMessage","id":"m1","text":"done"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(
        event,
        CodexEvent::ItemCompleted {
            item: Some(CodexItem::Thread(ThreadItem::AgentMessage(_)))
        }
    ));
}

#[test]
fn event_item_updated_with_camel_case_command() {
    let json = r#"{"type":"item.updated","item":{"type":"commandExecution","id":"c1","command":"ls","aggregatedOutput":"out","exitCode":1,"status":"failed"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(
        event,
        CodexEvent::ItemUpdated {
            item: Some(CodexItem::Thread(ThreadItem::CommandExecution(ref c)))
        } if c.exit_code == Some(1)
    ));
}

/// #827 part 1 — the actual wire frame from the issue's bug report. With
/// the old local mirror this parsed to `CodexEvent::Unknown` (the
/// `CodexItem` deserialization failed on the typed `kind` object, so the
/// outer event also failed and fell through `#[serde(other)]`) and
/// rendered nothing in the transcript. Now it parses successfully into
/// `ItemStarted { item: Some(FileChange { … }) }` and `render_item`
/// dispatches into the diff card.
#[test]
fn event_item_started_with_file_change_no_longer_silently_drops() {
    // Verbatim from the issue's wire dump.
    let json = r#"{
        "_created_at": "2026-05-18T23:04:21.140Z",
        "item": {
            "changes": [{
                "diff": "@@ -136,2 +136,3 @@\n     let hostname = props.session.hostname.clone();\n+    let session_agent_type = props.session.agent_type;\n",
                "kind": {"type": "update"},
                "path": "/home/meawoppl/repos/agent-portal-2/frontend/src/components/schedule_dialog.rs"
            }],
            "id": "call_apLovlbfsFz11MCYpiVcv0UK",
            "status": "inProgress",
            "type": "fileChange"
        },
        "type": "item.started"
    }"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    let CodexEvent::ItemStarted {
        item: Some(CodexItem::Thread(ThreadItem::FileChange(fc))),
    } = event
    else {
        panic!("expected ItemStarted{{FileChange}}, got {:?}", event);
    };
    assert_eq!(fc.changes.len(), 1);
    assert_eq!(
        fc.changes[0].path,
        "/home/meawoppl/repos/agent-portal-2/frontend/src/components/schedule_dialog.rs"
    );
    assert!(fc.changes[0].diff.contains("session_agent_type"));
}

/// #930 regression target — Codex emits compaction as an item lifecycle
/// event whose item type is now typed in codex-codes' app-server model. It
/// should parse through the SDK item and render via the compaction card,
/// not fall through to the raw JSON renderer.
#[test]
fn event_item_started_context_compaction_no_longer_renders_raw() {
    let json = r#"{
        "_created_at": "2026-06-01T23:58:42.384Z",
        "item": {
            "id": "9edb35c0-6b6b-407f-84e3-d03a03050a2a",
            "type": "contextCompaction",
            "startedAtMs": 1000,
            "completedAtMs": 1042
        },
        "type": "item.started"
    }"#;

    let event: CodexEvent = serde_json::from_str(json).unwrap();
    let CodexEvent::ItemStarted {
        item: Some(CodexItem::AppServer(item)),
    } = event
    else {
        panic!("expected ItemStarted{{ContextCompaction}}, got {:?}", event);
    };
    assert_eq!(item.started_at_ms, Some(1000));
    assert_eq!(item.completed_at_ms, Some(1042));
    let roundtrip = serde_json::to_value(&item).unwrap();
    assert_eq!(roundtrip["startedAtMs"], 1000);
    assert_eq!(roundtrip["completedAtMs"], 1042);
    let AppServerThreadItem::ContextCompaction { id } = &item.payload else {
        panic!("expected ContextCompaction item, got {:?}", item);
    };
    assert_eq!(id, "9edb35c0-6b6b-407f-84e3-d03a03050a2a");
    assert_eq!(
        codex_event_item_id(&serde_json::from_str::<CodexEvent>(json).unwrap()).as_deref(),
        Some("9edb35c0-6b6b-407f-84e3-d03a03050a2a")
    );
}

/// agent-portal#1049 — Codex emits multi-agent `collabAgentToolCall`
/// items (e.g. `spawnAgent`). They must parse through codex-codes'
/// app-server `ThreadItem` variant and render through the spawn-agent card,
/// not fall through to the raw JSON renderer.
#[test]
fn event_item_completed_collab_agent_tool_call() {
    let json = r#"{
        "type": "item.completed",
        "item": {
            "type": "collabAgentToolCall",
            "tool": "spawnAgent",
            "id": "call_i1HC5jbTllWgsrMnJjqmRU05",
            "model": "gpt-5.5",
            "reasoningEffort": "medium",
            "status": "completed",
            "senderThreadId": "019ed195-44b1-77e0-a234-10307ce08eac",
            "receiverThreadIds": ["019ed247-768f-7603-8c71-911fd841766e"],
            "agentsStates": {
                "019ed247-768f-7603-8c71-911fd841766e": { "status": "pendingInit" }
            },
            "prompt": "In /home/... inspect the current main branch shape ..."
        }
    }"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    let CodexEvent::ItemCompleted {
        item: Some(CodexItem::AppServer(item)),
    } = event
    else {
        panic!(
            "expected ItemCompleted{{CollabAgentToolCall}}, got {:?}",
            event
        );
    };
    let AppServerThreadItem::CollabAgentToolCall {
        agents_states,
        id,
        model,
        prompt,
        reasoning_effort,
        receiver_thread_ids,
        sender_thread_id,
        status,
        tool,
    } = &item.payload
    else {
        panic!("expected CollabAgentToolCall item, got {:?}", item);
    };
    assert_eq!(id, "call_i1HC5jbTllWgsrMnJjqmRU05");
    assert_eq!(tool, &serde_json::Value::String("spawnAgent".to_string()));
    assert_eq!(model.as_deref(), Some("gpt-5.5"));
    assert_eq!(
        reasoning_effort.as_ref().map(|effort| effort.0.as_str()),
        Some("medium")
    );
    assert_eq!(status, &serde_json::Value::String("completed".to_string()));
    assert_eq!(sender_thread_id, "019ed195-44b1-77e0-a234-10307ce08eac");
    assert_eq!(
        receiver_thread_ids.as_slice(),
        ["019ed247-768f-7603-8c71-911fd841766e"]
    );
    assert_eq!(agents_states.len(), 1);
    assert!(matches!(
        agents_states["019ed247-768f-7603-8c71-911fd841766e"].status,
        crate::components::renderers::codex::app_view::CollabAgentStatus::PendingInit
    ));
    assert!(prompt.as_deref().unwrap().contains("main branch"));

    assert_eq!(
        codex_event_item_id(&serde_json::from_str::<CodexEvent>(json).unwrap()).as_deref(),
        Some("call_i1HC5jbTllWgsrMnJjqmRU05")
    );
}

#[test]
fn event_unknown_type_falls_through() {
    let json = r#"{"type":"some.future.event","data":123}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, CodexEvent::Unknown));
}

#[test]
fn round_trip_codex_event() {
    let event = CodexEvent::TurnCompleted {
        usage: Some(CodexUsage {
            input_tokens: Some(100),
            cached_input_tokens: Some(50),
            output_tokens: Some(200),
            ..Default::default()
        }),
        duration_ms: Some(4200),
        turn_id: Some("turn-1".into()),
        status: Some("completed".into()),
    };
    let json = serde_json::to_string(&event).unwrap();
    let back: CodexEvent = serde_json::from_str(&json).unwrap();
    assert!(
        matches!(back, CodexEvent::TurnCompleted { usage: Some(ref u), duration_ms: Some(4200), .. } if u.output_tokens() == 200)
    );
}

// --- Terminal event detection via AgentFrameKind::is_terminator ---

#[test]
fn terminal_event_turn_completed() {
    let json = r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":20}}"#;
    let kind = AgentFrameRegistry::parse(json, shared::AgentType::Codex).kind();
    assert!(kind.is_terminator());
    assert_eq!(kind, AgentFrameKind::CodexTurnCompleted);
}

#[test]
fn terminal_event_turn_failed() {
    let json = r#"{"type":"turn.failed","error":{"message":"oops"}}"#;
    let kind = AgentFrameRegistry::parse(json, shared::AgentType::Codex).kind();
    assert!(kind.is_terminator());
    assert_eq!(kind, AgentFrameKind::CodexTurnFailed);
}

#[test]
fn terminal_event_item_completed_is_not_terminal() {
    let json = r#"{"type":"item.completed","item":{"type":"agent_message","id":"m1","text":"hi"}}"#;
    let kind = AgentFrameRegistry::parse(json, shared::AgentType::Codex).kind();
    assert!(!kind.is_terminator());
    assert_eq!(kind, AgentFrameKind::CodexItemCompleted);
}

#[test]
fn terminal_event_unknown_returns_none() {
    let json = r#"{"type":"something.else"}"#;
    let kind = AgentFrameRegistry::parse(json, shared::AgentType::Codex).kind();
    assert!(!kind.is_terminator());
    assert_eq!(kind, AgentFrameKind::RawJson);
}

// --- Streaming-delta / plan / diff variants ---

#[test]
fn event_turn_diff_updated() {
    let json = r#"{"type":"turn/diff/updated","params":{"diff":"--- a/foo\n+++ b/foo\n@@ -1 +1 @@\n-bar\n+baz\n","threadId":"x","turnId":"y"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    match event {
        CodexEvent::TurnDiffUpdated { params: Some(p) } => {
            assert!(p.diff.as_deref().unwrap().contains("+baz"));
            assert_eq!(p.thread_id.as_deref(), Some("x"));
            assert_eq!(p.turn_id.as_deref(), Some("y"));
        }
        other => panic!("expected TurnDiffUpdated, got {:?}", other),
    }
}

#[test]
fn event_file_change_patch_updated_camel_case() {
    // The wire here matches the *upstream* FileUpdateChange shape:
    // kind is the typed `{"type": "update"}` object, path/diff are
    // strings (not Option<String>). Pre-#827 the local mirror accepted
    // `"kind":"update"` as a bare string, but the wire never actually
    // shipped that shape — upstream's doc explicitly notes it.
    let json = r#"{"type":"item/fileChange/patchUpdated","params":{"changes":[{"path":"a.rs","kind":{"type":"update"},"diff":"--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n"}],"itemId":"i","threadId":"t","turnId":"u"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    match event {
        CodexEvent::FileChangePatchUpdated { params: Some(p) } => {
            let changes = p.changes.unwrap();
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].path, "a.rs");
            assert!(matches!(changes[0].kind, PatchChangeKind::Update { .. }));
            assert!(changes[0].diff.contains("+new"));
        }
        other => panic!("expected FileChangePatchUpdated, got {:?}", other),
    }
}

#[test]
fn event_turn_plan_updated() {
    let json = r#"{"type":"turn/plan/updated","params":{"plan":[{"status":"completed","step":"first"},{"status":"inProgress","step":"second"}],"explanation":"so far","threadId":"t","turnId":"u"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    match event {
        CodexEvent::TurnPlanUpdated { params: Some(p) } => {
            let plan = p.plan.unwrap();
            assert_eq!(plan.len(), 2);
            assert_eq!(plan[0].status.as_deref(), Some("completed"));
            assert_eq!(plan[1].status.as_deref(), Some("inProgress"));
            assert_eq!(p.explanation.as_deref(), Some("so far"));
        }
        other => panic!("expected TurnPlanUpdated, got {:?}", other),
    }
}

#[test]
fn event_thread_compacted() {
    let json = r#"{"type":"thread/compacted","params":{"threadId":"t","turnId":"u"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    match event {
        CodexEvent::ThreadCompacted { params: Some(p) } => {
            assert_eq!(p.thread_id.as_deref(), Some("t"));
            assert_eq!(p.turn_id.as_deref(), Some("u"));
        }
        other => panic!("expected ThreadCompacted, got {:?}", other),
    }
}

#[test]
fn event_plan_delta_typed_no_op() {
    let json = r#"{"type":"item/plan/delta","params":{"delta":"chunk","itemId":"i","threadId":"t","turnId":"u"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, CodexEvent::PlanDelta { .. }));
}

#[test]
fn event_reasoning_summary_part_added_typed_no_op() {
    let json = r#"{"type":"item/reasoning/summaryPartAdded","params":{"itemId":"i","summaryIndex":0,"threadId":"t","turnId":"u"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(
        event,
        CodexEvent::ReasoningSummaryPartAdded { .. }
    ));
}

#[test]
fn event_reasoning_text_delta_typed_no_op() {
    let json = r#"{"type":"item/reasoning/textDelta","params":{"contentIndex":0,"delta":"...","itemId":"i","threadId":"t","turnId":"u"}}"#;
    let event: CodexEvent = serde_json::from_str(json).unwrap();
    assert!(matches!(event, CodexEvent::ReasoningTextDelta { .. }));
}

#[test]
fn error_frames_keep_retry_and_action_metadata_with_legacy_fallback() {
    let retry: CodexEvent = serde_json::from_str(r#"{"type":"error","message":"try again","willRetry":true,"codexErrorInfo":"serverOverloaded"}"#).unwrap();
    let CodexEvent::Error { error } = retry else {
        panic!("expected error")
    };
    assert!(error.will_retry);
    assert!(error.action_hint().unwrap().contains("later"));
    let legacy: CodexEvent =
        serde_json::from_str(r#"{"type":"error","message":"old failure"}"#).unwrap();
    let CodexEvent::Error { error } = legacy else {
        panic!("expected legacy error")
    };
    assert!(!error.will_retry);
    assert_eq!(error.message.as_deref(), Some("old failure"));
}

#[test]
fn normalized_image_keeps_portal_media_separate_from_provider_reference() {
    let event: CodexEvent = serde_json::from_str(r#"{"type":"item.completed","item":{"type":"imageGeneration","id":"img","result":"","status":"completed","portalMedia":{"image_id":"01890000-0000-7000-8000-000000000001","uploaded":true}}}"#).unwrap();
    let CodexEvent::ItemCompleted {
        item: Some(CodexItem::AppServer(item)),
    } = event
    else {
        panic!("expected normalized image")
    };
    assert!(item.portal_media.as_ref().unwrap().uploaded);
    assert!(item.portal_media.as_ref().unwrap().image_id.is_some());
    assert!(
        matches!(&item.payload, AppServerThreadItem::ImageGeneration { image: crate::components::renderers::codex::app_view::GeneratedImageRef::Inline { result }, .. } if result.is_empty())
    );
}

#[test]
fn agent_message_keeps_file_environment_even_without_clocks_or_phase() {
    let environment = serde_json::json!({
        "environmentId":"remote", "cwd":"/work", "workspaceRoots":["/work"]
    });
    let item: CodexItem = serde_json::from_value(serde_json::json!({
        "type":"agentMessage", "id":"x", "text":"[source](src/lib.rs)",
        "fileEnvironment":environment
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(item).unwrap()["fileEnvironment"],
        environment
    );
}

#[test]
fn exec_compatible_items_keep_app_server_phase_and_clocks() {
    for item in [
        r#"{"type":"agentMessage","id":"x","text":"next step","phase":"commentary","startedAtMs":1000,"completedAtMs":4200}"#,
        r#"{"type":"commandExecution","id":"x","command":"ls","status":"completed","durationMs":3200,"startedAtMs":1000,"completedAtMs":4200}"#,
        r#"{"type":"mcpToolCall","id":"x","server":"docs","tool":"read","arguments":{},"status":"completed","durationMs":3200,"startedAtMs":1000,"completedAtMs":4200}"#,
    ] {
        let parsed: CodexItem = serde_json::from_str(item).unwrap();
        let CodexItem::ThreadWithMetadata { metadata, .. } = &parsed else {
            panic!("metadata discarded: {parsed:?}")
        };
        assert_eq!(metadata.started_at_ms, Some(1000));
        assert_eq!(metadata.completed_at_ms, Some(4200));
        assert_eq!(metadata.elapsed_ms(), Some(3200));
        let encoded = serde_json::to_string(&parsed).unwrap();
        let roundtrip: CodexItem = serde_json::from_str(&encoded).unwrap();
        assert!(matches!(roundtrip, CodexItem::ThreadWithMetadata { .. }));
    }
}

fn text(node: &yew::Html) -> String {
    use yew::virtual_dom::VNode;
    match node {
        VNode::VText(value) => value.text.to_string(),
        VNode::VTag(tag) => tag.children().map(text).unwrap_or_default(),
        VNode::VList(children) => children.iter().map(text).collect(),
        _ => String::new(),
    }
}

#[test]
fn generated_image_prefers_display_path_and_falls_back_for_older_servers() {
    for (display, expected) in [(Some("art.png"), "art.png"), (None, "/tmp/original.png")] {
        let event: CodexEvent = serde_json::from_value(serde_json::json!({
            "type":"item.completed", "item":{
                "type":"imageGeneration","id":"img","result":"","status":"completed",
                "savedPath":"/tmp/original.png","savedPathDisplay":display,
                "savedPathUri":"env://remote/tmp/original.png"
            }
        }))
        .unwrap();
        let rendered = super::super::render_codex_frame_content(&event, uuid::Uuid::nil()).unwrap();
        let label = text(&rendered);
        assert!(label.contains(expected), "{label}");
        assert!(!label.contains("env://"));
        assert_eq!(label.contains("/tmp/original.png"), display.is_none());
    }
}

#[test]
fn viewed_image_preserves_media_reference_and_reports_upload_outcome() {
    let wire = r#"{"type":"item.completed","item":{"type":"imageView","id":"view","path":"/tmp/fixture.png","portalMedia":{"uploaded":true,"image_id":"01890000-0000-7000-8000-000000000001"}}}"#;
    let event: CodexEvent = serde_json::from_str(wire).unwrap();
    let CodexEvent::ItemCompleted {
        item: Some(CodexItem::AppServer(item)),
    } = &event
    else {
        panic!("view item missing")
    };
    assert!(item.portal_media.as_ref().unwrap().uploaded);
    let rendered = super::super::render_codex_frame_content(&event, uuid::Uuid::nil()).unwrap();
    let text = text(&rendered);
    assert!(text.contains("View image"));
    assert!(text.contains("/tmp/fixture.png"));
    assert!(text.contains("Viewed image saved in the media message."));
}

#[test]
fn future_items_keep_the_entire_wire_value_and_lifecycle_id() {
    for stage in ["item.started", "item.updated", "item.completed"] {
        for item in [
            serde_json::json!({"id":"x", "type":"futureItem", "future":[1,2]}),
            serde_json::json!({"id":"x", "type":"agentMessage", "phase":"futurePhase", "text":"kept"}),
        ] {
            let wire = serde_json::json!({"type":stage,"item":item});
            let event: CodexEvent = serde_json::from_value(wire.clone()).unwrap();
            assert!(!event.has_known_view());
            assert_eq!(
                super::super::codex_event_item_id(&event).as_deref(),
                Some("x")
            );
            assert_eq!(serde_json::to_value(event).unwrap(), wire);
        }
    }
}

#[test]
fn sdk_archived_and_live_items_decode_into_portal_views() {
    let archived: codex_codes::io::items::ThreadItem = serde_json::from_value(
        serde_json::json!({"type":"command_execution","id":"cmd","command":"pwd","status":"completed","aggregated_output":"/tmp","exit_code":0})
    ).unwrap();
    let archived = serde_json::to_value(archived).unwrap();
    let view: CodexItem = serde_json::from_value(archived.clone()).unwrap();
    assert!(matches!(
        view,
        CodexItem::Thread(ThreadItem::CommandExecution(_))
    ));
    assert_eq!(serde_json::to_value(view).unwrap(), archived);

    let live: codex_codes::protocol::ThreadItem = serde_json::from_value(
        serde_json::json!({"type":"contextCompaction","id":"ctx","startedAtMs":1000,"completedAtMs":1700})
    ).unwrap();
    let live = serde_json::to_value(live).unwrap();
    let view: CodexItem = serde_json::from_value(live.clone()).unwrap();
    assert!(matches!(view, CodexItem::AppServer(_)));
    assert_eq!(serde_json::to_value(view).unwrap(), live);
}
