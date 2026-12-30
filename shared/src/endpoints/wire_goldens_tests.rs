//! Pinned wire-format goldens + serde round-trip coverage for every
//! WebSocket endpoint's tagged-union shape.
//!
//! Each `#[test]` asserts two things:
//! 1. The Rust variant serializes to a **pinned** JSON value (exact `type` tag
//!    and field names), so a rename or `serde(rename)` drift fails loudly.
//! 2. That JSON (and the surrounding tolerance for optional/legacy fields)
//!    round-trips: re-parsing yields the same variant + the important
//!    fields are retained.
//!
//! The goldens are `serde_json::Value`s, not raw strings, so object key *order*
//! is irrelevant — only names/values/tags are pinned. Where the legacy name
//! differs from the Rust name (e.g. `AgentInput` ↔ `"ClaudeInput"`), the test
//! pins the legacy on-the-wire spelling.
//!
//! Keep these tests **synchronous, in-memory, and free of I/O**: the WS
//! serialization boundary is pure serde and must stay testable without touching
//! the DB, the filesystem, or a real socket.

use crate::endpoints::{
    client::{ClientToServer, DeliveryMeta, HistoryEntry, PortalMeta, ServerToClient},
    launcher::{LauncherToServer, ServerToLauncher, SessionExitReason},
    session::{ProxyToServer, ServerToProxy},
    types::{
        ContinuationReason, PermissionResponseFields, RegisterFields, SubagentRetryStatus,
        TunnelDataFields,
    },
    TunnelFrame,
};
use crate::{AgentType, InputDeliveryStage, SendMode, SessionStatus, TunnelRefuseReason};
use serde_json::json;
use uuid::Uuid;
use ws_bridge::WsCodec;

fn nil() -> Uuid {
    Uuid::nil()
}

fn roundtrip_json<T>(v: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
{
    let s = serde_json::to_string(v).unwrap();
    serde_json::from_str(&s).unwrap()
}

fn assert_golden<T>(value: &T, expected: serde_json::Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
{
    let got = serde_json::to_value(value).unwrap();
    assert_eq!(
        got,
        expected,
        "golden mismatch for {}: got {:#}",
        std::any::type_name::<T>(),
        got
    );
    // And it round-trips.
    let back: T = serde_json::from_value(got).unwrap();
    let re = serde_json::to_value(&back).unwrap();
    assert_eq!(re, expected);
}

// ── shared helpers ─────────────────────────────────────────────────────

fn reg_fields(session_name: &str) -> RegisterFields {
    RegisterFields {
        protocol_version: None,
        session_id: nil(),
        session_name: session_name.into(),
        auth_token: None,
        working_directory: "/tmp".into(),
        resuming: false,
        git_branch: None,
        replay_after: None,
        client_version: None,
        replaces_session_id: None,
        hostname: None,
        launcher_id: None,
        agent_type: AgentType::Claude,
        repo_url: None,
        scheduled_task_id: None,
        claude_args: Vec::new(),
        capabilities: Vec::new(),
    }
}

// ── ClientToServer ─────────────────────────────────────────────────────

#[test]
fn client_to_server_register_golden() {
    let msg = ClientToServer::Register(reg_fields("s"));
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "Register");
    assert_eq!(v["session_name"], "s");
    assert_eq!(v["session_id"], "00000000-0000-0000-0000-000000000000");
    assert_eq!(v["working_directory"], "/tmp");
    assert_eq!(v["agent_type"], "claude");
    // capabilities defaults to [] — pins the flatten-safe default.
    assert_eq!(v["capabilities"], json!([]));
    let _: ClientToServer = serde_json::from_value(v).unwrap();
}

#[test]
fn client_to_server_agent_input_golden_uses_legacy_claude_tag() {
    let id = Uuid::from_u128(7);
    let msg = ClientToServer::AgentInput {
        content: json!({"text": "hi"}),
        send_mode: Some(SendMode::Wiggum),
        reasoning_effort: Some(crate::ReasoningEffort::High),
        client_msg_id: Some(id),
    };
    assert_golden(
        &msg,
        json!({
            "type": "ClaudeInput",
            "content": {"text": "hi"},
            "send_mode": "wiggum",
            "reasoning_effort": "high",
            "client_msg_id": "00000000-0000-0000-0000-000000000007"
        }),
    );
    // Older client omits client_msg_id → defaults to None.
    let parsed: ClientToServer = serde_json::from_value(json!({
        "type": "ClaudeInput",
        "content": {"text": "hi"}
    }))
    .unwrap();
    match parsed {
        ClientToServer::AgentInput {
            client_msg_id,
            send_mode,
            reasoning_effort,
            ..
        } => {
            assert_eq!(client_msg_id, None);
            assert_eq!(send_mode, None);
            assert_eq!(reasoning_effort, None);
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn client_to_server_interrupt_golden() {
    let msg = ClientToServer::Interrupt;
    assert_golden(&msg, json!({"type": "Interrupt"}));
}

#[test]
fn client_to_server_permission_response_golden() {
    let msg = ClientToServer::PermissionResponse(PermissionResponseFields {
        request_id: "r1".into(),
        allow: true,
        input: Some(json!({"x": 1})),
        permissions: vec![],
        reason: None,
    });
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "PermissionResponse");
    assert_eq!(v["request_id"], "r1");
    assert_eq!(v["allow"], true);
    let _: ClientToServer = serde_json::from_value(v).unwrap();
}

#[test]
fn client_to_server_schedule_limit_continuation_golden() {
    let cid = nil();
    let msg = ClientToServer::ScheduleLimitContinuation {
        continuation_id: cid,
    };
    assert_golden(
        &msg,
        json!({
            "type": "ScheduleLimitContinuation",
            "continuation_id": "00000000-0000-0000-0000-000000000000"
        }),
    );
}

// ── ServerToClient ─────────────────────────────────────────────────────

#[test]
fn server_to_client_agent_output_golden_uses_legacy_claude_tag() {
    let msg = ServerToClient::AgentOutput {
        content: json!({"type": "assistant", "text": "hi"}),
        agent_type: AgentType::Codex,
        meta: None,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "ClaudeOutput");
    assert_eq!(v["agent_type"], "codex");
    assert_eq!(v["content"]["text"], "hi");
    // meta omitted when None — keeps wire bytes identical to pre-#784.
    assert!(v.get("meta").is_none());
    let _: ServerToClient = serde_json::from_value(v).unwrap();

    // Frame without meta still parses when agent_type is present.
    let without_meta: ServerToClient = serde_json::from_value(json!({
        "type": "ClaudeOutput",
        "content": {"hello": "world"},
        "agent_type": "claude"
    }))
    .unwrap();
    match without_meta {
        ServerToClient::AgentOutput {
            agent_type, meta, ..
        } => {
            assert_eq!(agent_type, AgentType::Claude);
            assert!(meta.is_none());
        }
        _ => panic!("wrong variant"),
    }
    // Missing agent_type is rejected rather than silently misattributed.
    assert!(serde_json::from_value::<ServerToClient>(json!({
        "type": "ClaudeOutput",
        "content": {"hello": "world"}
    }))
    .is_err());
}

#[test]
fn server_to_client_history_batch_golden() {
    let msg = ServerToClient::HistoryBatch {
        entries: vec![HistoryEntry {
            content: json!({"type": "assistant", "text": "hi"}),
            meta: None,
        }],
        last_created_at: Some("2026-05-18T00:00:00.000000".to_string()),
        truncated: false,
        replay_complete: false,
    };
    assert_golden(
        &msg,
        json!({
            "type": "HistoryBatch",
            "entries": [{"content": {"type": "assistant", "text": "hi"}}],
            "last_created_at": "2026-05-18T00:00:00.000000"
        }),
    );
    // Legacy frame with `messages` key degrades to empty batch.
    let parsed: ServerToClient =
        serde_json::from_value(json!({"type": "HistoryBatch", "messages": [{"type": "portal"}]}))
            .unwrap();
    match parsed {
        ServerToClient::HistoryBatch {
            entries,
            last_created_at,
            ..
        } => {
            assert!(entries.is_empty());
            assert!(last_created_at.is_none());
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn server_to_client_input_progress_golden_for_every_stage() {
    let id = Uuid::from_u128(42);
    let mapping = [
        (InputDeliveryStage::ServerReceived, "server_received"),
        (InputDeliveryStage::ProxyReceived, "proxy_received"),
        (InputDeliveryStage::AgentAccepted, "agent_accepted"),
        (InputDeliveryStage::Failed, "failed"),
    ];
    for (stage, wire) in mapping {
        let msg = ServerToClient::InputProgress {
            client_msg_id: id,
            stage,
            message: None,
            queued: false,
        };
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["type"], "InputProgress");
        assert_eq!(v["stage"], wire);
        match serde_json::from_value::<ServerToClient>(v).unwrap() {
            ServerToClient::InputProgress {
                client_msg_id,
                stage: s,
                ..
            } => {
                assert_eq!(client_msg_id, id);
                assert_eq!(s, stage);
            }
            _ => panic!("wrong variant"),
        }
    }
}

#[test]
fn server_to_client_input_progress_queued_is_additive() {
    let id = Uuid::from_u128(0x22222222222222222222222222222222);
    let queued = ServerToClient::InputProgress {
        client_msg_id: id,
        stage: InputDeliveryStage::ServerReceived,
        message: None,
        queued: true,
    };
    assert_golden(
        &queued,
        json!({"type": "InputProgress", "client_msg_id": id, "stage": "server_received", "queued": true}),
    );
    // Omitted when false, so the ordinary frames are byte-identical, and a
    // frame without it decodes as not queued.
    let plain = json!({"type": "InputProgress", "client_msg_id": id, "stage": "server_received"});
    assert_golden(
        &ServerToClient::InputProgress {
            client_msg_id: id,
            stage: InputDeliveryStage::ServerReceived,
            message: None,
            queued: false,
        },
        plain,
    );
}

#[test]
fn server_to_client_forwards_changed_open_hint_is_backward_compatible() {
    let session_id = Uuid::from_u128(0x11111111111111111111111111111111);
    assert_golden(
        &ServerToClient::ForwardsChanged {
            session_id,
            open_preview: false,
        },
        json!({
            "type": "ForwardsChanged",
            "session_id": "11111111-1111-1111-1111-111111111111"
        }),
    );
    assert_golden(
        &ServerToClient::ForwardsChanged {
            session_id,
            open_preview: true,
        },
        json!({
            "type": "ForwardsChanged",
            "session_id": "11111111-1111-1111-1111-111111111111",
            "open_preview": true
        }),
    );

    let legacy: ServerToClient = serde_json::from_value(json!({
        "type": "ForwardsChanged",
        "session_id": "11111111-1111-1111-1111-111111111111"
    }))
    .unwrap();
    assert!(matches!(
        legacy,
        ServerToClient::ForwardsChanged {
            open_preview: false,
            ..
        }
    ));
}

#[test]
fn server_to_client_error_golden() {
    let msg = ServerToClient::Error {
        message: "boom".into(),
    };
    assert_golden(&msg, json!({"type": "Error", "message": "boom"}));
}

#[test]
fn server_to_client_session_status_golden() {
    let msg = ServerToClient::SessionStatus {
        status: SessionStatus::Active,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "SessionStatus");
    assert_eq!(v["status"], "active");
    let _: ServerToClient = serde_json::from_value(v).unwrap();
}

#[test]
fn server_to_client_server_shutdown_golden() {
    let msg = ServerToClient::ServerShutdown {
        reason: "update".into(),
        reconnect_delay_ms: 5000,
    };
    assert_golden(
        &msg,
        json!({"type": "ServerShutdown", "reason": "update", "reconnect_delay_ms": 5000}),
    );
    let _: ServerToClient = serde_json::from_value(
        json!({"type":"ServerShutdown","reason":"update","reconnect_delay_ms":5000}),
    )
    .unwrap();
}

#[test]
fn server_to_launcher_server_shutdown_golden() {
    let msg = ServerToLauncher::ServerShutdown {
        reason: "update".into(),
        reconnect_delay_ms: 5000,
    };
    assert_golden(
        &msg,
        json!({"type": "ServerShutdown", "reason": "update", "reconnect_delay_ms": 5000}),
    );
    // Cross-check: same JSON must parse in all three server→X enums.
    let _: ServerToClient = serde_json::from_value(
        json!({"type":"ServerShutdown","reason":"update","reconnect_delay_ms":5000}),
    )
    .unwrap();
    let _: ServerToProxy = serde_json::from_value(
        json!({"type":"ServerShutdown","reason":"update","reconnect_delay_ms":5000}),
    )
    .unwrap();
}

#[test]
fn server_to_client_turn_metrics_roundtrips_via_json_fixture() {
    // Pinned fixture: the proxy-emit shape (no id, minimal fields) must
    // deserialize, and the backend-broadcast shape (with id populated)
    // round-trips through Value.
    let fixture = json!({
        "type": "TurnMetrics",
        "session_id": "00000000-0000-0000-0000-000000000000",
        "agent_type": "claude",
        "started_at": "2026-01-01T00:00:00Z",
        "input_tokens": 100,
        "output_tokens": 50
    });
    let parsed: ServerToClient = serde_json::from_value(fixture.clone()).unwrap();
    match parsed {
        ServerToClient::TurnMetrics(m) => {
            assert_eq!(m.session_id, nil());
            assert_eq!(m.agent_type, AgentType::Claude);
            assert_eq!(m.input_tokens, 100);
        }
        _ => panic!("wrong variant"),
    }
    // A second fixture with codex shape round-trips through Value too.
    let fixture2 = json!({
        "type": "TurnMetrics",
        "session_id": "00000000-0000-0000-0000-000000000000",
        "agent_type": "codex",
        "started_at": "2026-01-01T00:00:00Z",
        "input_tokens": 10,
        "output_tokens": 20
    });
    let parsed2: ServerToClient = serde_json::from_value(fixture2).unwrap();
    match parsed2 {
        ServerToClient::TurnMetrics(m) => assert_eq!(m.agent_type, AgentType::Codex),
        _ => panic!("wrong variant"),
    }
}

#[test]
fn server_to_client_tool_progress_golden() {
    let msg = ServerToClient::ToolProgress {
        tool_use_id: "t1".into(),
        parent_tool_use_id: Some("p1".into()),
        tool_name: "Bash".into(),
        elapsed_time_seconds: 12.5,
        subagent_type: None,
        subagent_retry: Some(SubagentRetryStatus {
            attempt: 2,
            max_retries: 5,
            error_category: "overloaded".into(),
        }),
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "ToolProgress");
    assert_eq!(v["tool_use_id"], "t1");
    assert_eq!(v["tool_name"], "Bash");
    let back: ServerToClient = serde_json::from_value(v).unwrap();
    match back {
        ServerToClient::ToolProgress {
            tool_use_id,
            subagent_retry,
            ..
        } => {
            assert_eq!(tool_use_id, "t1");
            assert_eq!(subagent_retry.unwrap().attempt, 2);
        }
        _ => panic!("wrong variant"),
    }
}

// ── ProxyToServer ──────────────────────────────────────────────────────

#[test]
fn proxy_to_server_input_progress_ack_reason_is_additive() {
    let session_id = Uuid::from_u128(1);
    let client_msg_id = Uuid::from_u128(2);
    // An older proxy's ack has no reason.
    let old = json!({"type": "InputProgressAck", "session_id": session_id, "client_msg_id": client_msg_id, "stage": "failed"});
    assert_golden(
        &ProxyToServer::InputProgressAck {
            session_id,
            client_msg_id,
            stage: InputDeliveryStage::Failed,
            message: None,
        },
        old,
    );
    let mut with_reason = json!({"type": "InputProgressAck", "session_id": session_id, "client_msg_id": client_msg_id, "stage": "failed"});
    with_reason["message"] = json!("The agent rejected this input");
    assert_golden(
        &ProxyToServer::InputProgressAck {
            session_id,
            client_msg_id,
            stage: InputDeliveryStage::Failed,
            message: Some("The agent rejected this input".into()),
        },
        with_reason,
    );
}

#[test]
fn proxy_to_server_register_golden() {
    let msg = ProxyToServer::Register(reg_fields("s"));
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "Register");
    assert_eq!(v["session_name"], "s");
    let _: ProxyToServer = serde_json::from_value(v).unwrap();
    // Legacy register (no capabilities) defaults to empty.
    let parsed: ProxyToServer = serde_json::from_value(json!({
        "type": "Register",
        "session_id": "00000000-0000-0000-0000-000000000000",
        "session_name": "s",
        "auth_token": null,
        "working_directory": "/tmp"
    }))
    .unwrap();
    match parsed {
        ProxyToServer::Register(r) => assert!(r.capabilities.is_empty()),
        _ => panic!("wrong variant"),
    }
}

#[test]
fn proxy_to_server_agent_output_golden_uses_legacy_tag() {
    let msg = ProxyToServer::AgentOutput {
        content: json!({"type": "assistant"}),
        agent_type: AgentType::Muse,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "ClaudeOutput");
    assert_eq!(v["agent_type"], "muse");
    match serde_json::from_value::<ProxyToServer>(v).unwrap() {
        ProxyToServer::AgentOutput { agent_type, .. } => assert_eq!(agent_type, AgentType::Muse),
        _ => panic!("wrong variant"),
    }
    // Missing agent_type is rejected rather than silently misattributed.
    assert!(serde_json::from_value::<ProxyToServer>(json!({
        "type": "ClaudeOutput",
        "content": {"hello": "world"}
    }))
    .is_err());
}

#[test]
fn proxy_to_server_sequenced_output_golden() {
    let msg = ProxyToServer::SequencedOutput {
        seq: 3,
        content: json!({"hello": "world"}),
        agent_type: AgentType::Codex,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "SequencedOutput");
    assert_eq!(v["seq"], 3);
    assert_eq!(v["agent_type"], "codex");
    let back: ProxyToServer = serde_json::from_value(v).unwrap();
    match back {
        ProxyToServer::SequencedOutput {
            seq, agent_type, ..
        } => {
            assert_eq!(seq, 3);
            assert_eq!(agent_type, AgentType::Codex);
        }
        _ => panic!("wrong variant"),
    }
    assert!(serde_json::from_value::<ProxyToServer>(json!({
        "type": "SequencedOutput",
        "seq": 3,
        "content": {"hello": "world"}
    }))
    .is_err());
}

#[test]
fn proxy_to_server_heartbeat_golden() {
    let msg = ProxyToServer::Heartbeat;
    assert_golden(&msg, json!({"type": "Heartbeat"}));
}

#[test]
fn proxy_to_server_tool_progress_golden() {
    let msg = ProxyToServer::ToolProgress {
        session_id: nil(),
        tool_use_id: "t1-heartbeat-1".into(),
        parent_tool_use_id: Some("t1".into()),
        tool_name: "Bash".into(),
        elapsed_time_seconds: 30.0,
        subagent_type: Some("Explore".into()),
        subagent_retry: None,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "ToolProgress");
    assert_eq!(v["tool_name"], "Bash");
    match roundtrip_json(&msg) {
        ProxyToServer::ToolProgress { session_id, .. } => assert_eq!(session_id, nil()),
        _ => panic!("wrong variant"),
    }
}

#[test]
fn proxy_to_server_ephemeral_golden() {
    let msg = ProxyToServer::Ephemeral {
        session_id: nil(),
        payload: json!({"kind": "tick", "n": 1}),
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "Ephemeral");
    assert_eq!(v["payload"]["kind"], "tick");
    let _: ProxyToServer = serde_json::from_value(v).unwrap();
}

// ── ServerToProxy ──────────────────────────────────────────────────────

#[test]
fn server_to_proxy_register_ack_golden_omits_absent_ticket() {
    let ack = ServerToProxy::RegisterAck {
        protocol_version: None,
        success: true,
        session_id: nil(),
        error: None,
        max_image_mb: 10,
        retryable: false,
        tunnel_data_ticket: None,
        tunnel_sizing: None,
    };
    let v = serde_json::to_value(&ack).unwrap();
    assert_eq!(v["type"], "RegisterAck");
    assert_eq!(v["success"], true);
    assert_eq!(v["max_image_mb"], 10);
    assert!(v.get("tunnel_data_ticket").is_none());
    assert!(v.get("tunnel_sizing").is_none());
    // Legacy ack (just success + max_image_mb) parses.
    let parsed: ServerToProxy =
        serde_json::from_value(json!({"type":"RegisterAck","success":true,"session_id":"00000000-0000-0000-0000-000000000000","max_image_mb":10})).unwrap();
    match parsed {
        ServerToProxy::RegisterAck {
            tunnel_data_ticket,
            tunnel_sizing,
            ..
        } => {
            assert!(tunnel_data_ticket.is_none());
            assert!(tunnel_sizing.is_none());
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn automated_reminder_keeps_raw_body_until_wire_conversion() {
    use crate::system_reminder::{split_collapsible_notices, Segment};
    use crate::PortalMessage;

    let body = "Use <session-id> & quote </system-reminder> here";
    let reminder = PortalMessage::automated_reminder("Working group".into(), body.into());
    let envelope = reminder.to_json();
    assert_eq!(envelope["content"][0]["body"], body);
    let (content, automated) = PortalMessage::input_wire_parts(envelope);
    assert!(automated);
    assert_eq!(
        split_collapsible_notices(content.as_str().unwrap()),
        vec![Segment::Reminder(
            "Use <session-id> & quote &lt;/system-reminder&gt; here".into()
        )]
    );
    assert!(PortalMessage::reminder("Display only".into(), body.into())
        .agent_facing_text()
        .is_none());
}

#[test]
fn automated_prompt_keeps_durable_provenance_and_legacy_wire_text() {
    let envelope = crate::PortalMessage::automated_prompt("/literal @file".into()).to_json();
    let (content, automated) = crate::PortalMessage::input_wire_parts(envelope.clone());
    assert!(automated);
    assert_eq!(content, serde_json::Value::String("/literal @file".into()));
    assert_eq!(
        crate::PortalMessage::input_with_provenance(content.clone(), automated),
        envelope
    );
    let msg = ServerToProxy::AgentInput {
        content,
        automated,
        send_mode: None,
        reasoning_effort: None,
    };
    let wire = serde_json::to_string(&msg).unwrap();
    // The additive flag is ignored by old proxies, whose payload stays text.
    #[derive(serde::Deserialize)]
    struct LegacyInput {
        content: String,
    }
    let legacy: LegacyInput = serde_json::from_str(&wire).unwrap();
    assert_eq!(legacy.content, "/literal @file");
    let old_wire = r#"{"type":"ClaudeInput","content":"/human @file"}"#;
    assert!(matches!(
        serde_json::from_str::<ServerToProxy>(old_wire).unwrap(),
        ServerToProxy::AgentInput {
            automated: false,
            ..
        }
    ));
}

#[test]
fn server_to_proxy_sequenced_input_golden() {
    let msg = ServerToProxy::SequencedInput {
        session_id: nil(),
        seq: 5,
        content: json!({"text": "hello"}),
        automated: false,
        send_mode: Some(SendMode::Wiggum),
        reasoning_effort: Some(crate::ReasoningEffort::Xhigh),
        client_msg_id: None,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "SequencedInput");
    assert_eq!(v["seq"], 5);
    assert_eq!(v["send_mode"], "wiggum");
    assert_eq!(v["reasoning_effort"], "xhigh");
    let back: ServerToProxy = serde_json::from_value(v).unwrap();
    match back {
        ServerToProxy::SequencedInput {
            seq,
            send_mode,
            reasoning_effort,
            ..
        } => {
            assert_eq!(seq, 5);
            assert_eq!(send_mode, Some(SendMode::Wiggum));
            assert_eq!(reasoning_effort, Some(crate::ReasoningEffort::Xhigh));
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn server_to_proxy_server_shutdown_and_terminated_goldens() {
    let sd = ServerToProxy::ServerShutdown {
        reason: "update".into(),
        reconnect_delay_ms: 5000,
    };
    assert_golden(
        &sd,
        json!({"type":"ServerShutdown","reason":"update","reconnect_delay_ms":5000}),
    );
    let st = ServerToProxy::SessionTerminated {
        reason: "stopped".into(),
    };
    assert_golden(&st, json!({"type":"SessionTerminated","reason":"stopped"}));
}

#[test]
fn server_to_proxy_tunnel_data_golden() {
    let msg = ServerToProxy::TunnelData(TunnelDataFields {
        stream_id: nil(),
        data_base64: "aGVsbG8=".into(),
    });
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "TunnelData");
    assert_eq!(v["data_base64"], "aGVsbG8=");
    let _: ServerToProxy = serde_json::from_value(v).unwrap();
}

#[test]
fn server_to_client_session_exited_reason_is_additive() {
    let session_id = Uuid::nil();
    // An older backend sends no reason.
    let old: ServerToClient = serde_json::from_value(
        json!({"type": "SessionExited", "session_id": session_id, "exit_code": 0}),
    )
    .unwrap();
    assert!(matches!(
        old,
        ServerToClient::SessionExited { reason: None, .. }
    ));
    let owner = ServerToClient::SessionExited {
        session_id,
        exit_code: Some(1),
        reason: Some(SessionExitReason::CrashedEarly),
    };
    assert_golden(
        &owner,
        json!({"type": "SessionExited", "session_id": session_id, "exit_code": 1, "reason": "crashed_early"}),
    );
    // The members' bare form omits the reason (never null).
    let bare = ServerToClient::SessionExited {
        session_id,
        exit_code: None,
        reason: None,
    };
    assert_golden(
        &bare,
        json!({"type": "SessionExited", "session_id": session_id, "exit_code": null}),
    );

    // Deployed clients decode both forms: the shape shipped before reasons,
    // and the one with a non-optional reason defaulting to Completed, which
    // reads the bare form as an ordinary completion (no failure recorded).
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum BeforeReasons {
        SessionExited { session_id: Uuid },
    }
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum DefaultedReason {
        SessionExited {
            #[serde(default)]
            reason: SessionExitReason,
        },
    }
    for frame in [&owner, &bare] {
        let wire = serde_json::to_value(frame).unwrap();
        let BeforeReasons::SessionExited { session_id: id } =
            serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(id, session_id);
        let DefaultedReason::SessionExited { reason } = serde_json::from_value(wire).unwrap();
        let expected = match frame {
            ServerToClient::SessionExited { reason, .. } => reason.unwrap_or_default(),
            _ => unreachable!(),
        };
        assert_eq!(reason, expected);
    }
}

// ── Launcher ───────────────────────────────────────────────────────────

#[test]
fn launcher_to_server_exit_reason_defaults() {
    // Older launcher omits `reason` → Completed (neutral default).
    let parsed: LauncherToServer =
        serde_json::from_value(json!({"type":"SessionExited","session_id":"00000000-0000-0000-0000-000000000000","exit_code":0})).unwrap();
    match parsed {
        LauncherToServer::SessionExited { reason, .. } => {
            assert_eq!(reason, SessionExitReason::Completed)
        }
        _ => panic!("wrong variant"),
    }
    assert_eq!(
        serde_json::to_value(SessionExitReason::CrashedEarly).unwrap(),
        "crashed_early"
    );
}

#[test]
fn launcher_server_to_launcher_launch_roundtrip_golden() {
    let msg = ServerToLauncher::LaunchSession {
        launch_epoch: None,
        plugin_selection: None,
        history_restore: None,
        request_id: nil(),
        user_id: nil(),
        auth_token: "tok".into(),
        working_directory: "/home".into(),
        session_name: Some("my-session".into()),
        claude_args: vec!["--verbose".into()],
        agent_type: AgentType::Claude,
        scheduled_task_id: None,
        resume_session_id: None,
        resume: None,
        create_worktree: false,
        worktree_branch: None,
        scratch_worktree: false,
        fork_from_session_id: None,
        fork_point_turn_id: None,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "LaunchSession");
    assert_eq!(v["working_directory"], "/home");
    let back: ServerToLauncher = serde_json::from_value(v).unwrap();
    match back {
        ServerToLauncher::LaunchSession {
            working_directory,
            claude_args,
            ..
        } => {
            assert_eq!(working_directory, "/home");
            assert_eq!(claude_args, vec!["--verbose"]);
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn launcher_to_server_request_launch_golden() {
    let msg = LauncherToServer::RequestLaunch {
        durable: false,
        request_id: nil(),
        working_directory: "/home/user/project".into(),
        session_name: Some("my-project".into()),
        claude_args: vec!["--verbose".into()],
        agent_type: AgentType::Claude,
        scheduled_task_id: None,
        last_session_id: None,
        continuation_id: None,
        worktree: crate::WorktreeMode::None,
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "RequestLaunch");
    assert_eq!(v["working_directory"], "/home/user/project");
    assert_eq!(v["session_name"], "my-project");
    let _: LauncherToServer = serde_json::from_value(v).unwrap();
}

// ── Tunnel binary (binary-framed, not JSON) ────────────────────────────

#[test]
fn tunnel_frame_tags_stable_golden() {
    // Re-pin the same constants the tunnel.rs test pins, via the public
    // API (encode) — catches a drift where the codec's tag literal
    // diverges from the const but the const list still looks right.
    let tag = |frame: &TunnelFrame| match frame.encode().unwrap() {
        ws_bridge::WsMessage::Binary(b) => b[0],
        other => panic!("expected binary {other:?}"),
    };
    assert_eq!(
        tag(&TunnelFrame::Hello {
            ticket: String::new()
        }),
        0x00
    );
    assert_eq!(
        tag(&TunnelFrame::Open {
            stream_id: nil(),
            port: 1
        }),
        0x01
    );
    assert_eq!(tag(&TunnelFrame::Opened { stream_id: nil() }), 0x02);
    assert_eq!(
        tag(&TunnelFrame::Refused {
            stream_id: nil(),
            reason: TunnelRefuseReason::NoListener
        }),
        0x03
    );
    assert_eq!(
        tag(&TunnelFrame::Data {
            stream_id: nil(),
            bytes: vec![]
        }),
        0x04
    );
    assert_eq!(
        tag(&TunnelFrame::Window {
            stream_id: nil(),
            add_bytes: 0
        }),
        0x05
    );
    assert_eq!(
        tag(&TunnelFrame::Close {
            stream_id: nil(),
            reason: None
        }),
        0x06
    );
}

// ── Cross-cutting: path stability + PortalMeta invariants ──────────────

#[test]
fn endpoint_paths_golden() {
    use crate::endpoints::{ClientEndpoint, LauncherEndpoint, SessionEndpoint, TunnelDataEndpoint};
    use ws_bridge::WsEndpoint;
    assert_eq!(SessionEndpoint::PATH, "/ws/session");
    assert_eq!(ClientEndpoint::PATH, "/ws/client");
    assert_eq!(LauncherEndpoint::PATH, "/ws/launcher");
    assert_eq!(TunnelDataEndpoint::PATH, "/ws/session/data");
    assert_ne!(SessionEndpoint::PATH, TunnelDataEndpoint::PATH);
}

#[test]
fn portal_meta_default_omits_empty_fields_and_roundtrips() {
    let empty = PortalMeta::default();
    assert_eq!(serde_json::to_value(&empty).unwrap(), json!({}));
    let m = PortalMeta {
        message_id: None,
        source_created_at: None,
        created_at: Some("2026-06-26T12:00:00.000000".into()),
        source: Some(crate::endpoints::client::MessageSource::Portal),
        delivery: Some(DeliveryMeta {
            client_msg_id: nil(),
            stage: Some(InputDeliveryStage::ProxyReceived),
            message: None,
            queued: false,
        }),
    };
    assert_eq!(roundtrip_json(&m), m);
}

#[test]
fn continuation_reason_wire_strings_stable() {
    // The DB column and the JSON value must match as_wire().
    assert_eq!(ContinuationReason::Limit.as_wire(), "limit");
    assert_eq!(ContinuationReason::Overloaded.as_wire(), "overloaded");
    assert_eq!(
        serde_json::to_value(ContinuationReason::Limit).unwrap(),
        "limit"
    );
    assert_eq!(
        ContinuationReason::from_wire("limit"),
        Some(ContinuationReason::Limit)
    );
    assert_eq!(ContinuationReason::from_wire("bogus"), None);
}

#[test]
fn server_to_client_agent_progress_golden() {
    let msg = ServerToClient::AgentProgress {
        bars: vec![
            crate::api::ProgressBar {
                id: "build".into(),
                label: Some("Building".into()),
                fraction: Some(0.25),
            },
            crate::api::ProgressBar {
                id: "wait".into(),
                label: None,
                fraction: None,
            },
        ],
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "AgentProgress");
    assert_eq!(v["bars"][0]["id"], "build");
    assert_eq!(v["bars"][0]["fraction"], 0.25);
    assert!(v["bars"][1].get("fraction").is_none());
    assert!(v["bars"][1].get("label").is_none());
    let back: ServerToClient = serde_json::from_value(v).unwrap();
    match back {
        ServerToClient::AgentProgress { bars } => assert_eq!(bars.len(), 2),
        _ => panic!("wrong variant"),
    }
}

#[test]
fn server_to_client_session_progress_golden() {
    let session_id = Uuid::nil();
    let msg = ServerToClient::SessionProgress {
        session_id,
        fraction: Some(0.5),
    };
    let v = serde_json::to_value(&msg).unwrap();
    assert_eq!(v["type"], "SessionProgress");
    assert_eq!(v["fraction"], 0.5);
    let back: ServerToClient = serde_json::from_value(v).unwrap();
    assert!(matches!(
        back,
        ServerToClient::SessionProgress {
            fraction: Some(_),
            ..
        }
    ));

    let cleared = serde_json::to_value(ServerToClient::SessionProgress {
        session_id,
        fraction: None,
    })
    .unwrap();
    assert!(cleared.get("fraction").is_none());
}

#[test]
fn server_to_client_session_progress_reset_golden() {
    let v = serde_json::to_value(ServerToClient::SessionProgressReset).unwrap();
    assert_eq!(v["type"], "SessionProgressReset");
    assert!(matches!(
        serde_json::from_value::<ServerToClient>(v).unwrap(),
        ServerToClient::SessionProgressReset
    ));
}

#[test]
fn explicit_transport_version_survives_registration_and_ack() {
    let mut fields = reg_fields("current");
    fields.protocol_version = Some(crate::protocol::PROTOCOL_VERSION);
    let value = serde_json::to_value(ProxyToServer::Register(fields)).unwrap();
    assert_eq!(value["protocol_version"], json!(1));
    let decoded: ProxyToServer = serde_json::from_value(value).unwrap();
    assert!(matches!(
        decoded,
        ProxyToServer::Register(RegisterFields {
            protocol_version: Some(1),
            ..
        })
    ));

    assert_golden(
        &ServerToProxy::RegisterAck {
            protocol_version: Some(1),
            success: false,
            session_id: nil(),
            error: Some("Incompatible protocol".into()),
            max_image_mb: 20,
            retryable: false,
            tunnel_data_ticket: None,
            tunnel_sizing: None,
        },
        json!({"type":"RegisterAck","protocol_version":1,"success":false,
        "session_id":nil(),"error":"Incompatible protocol","max_image_mb":20,"retryable":false}),
    );
}

#[test]
fn legacy_ack_missing_version_remains_version_one() {
    let ack: ServerToProxy = serde_json::from_value(json!({
        "type":"RegisterAck","success":true,"session_id":nil(),"max_image_mb":20
    }))
    .unwrap();
    let ServerToProxy::RegisterAck {
        protocol_version, ..
    } = ack
    else {
        unreachable!()
    };
    assert_eq!(protocol_version, None);
    assert!(crate::protocol::check_protocol_version(protocol_version, "server").is_ok());
}

#[test]
fn browser_hello_wire_contract() {
    assert_golden(
        &ClientToServer::Hello {
            protocol_version: 1,
            capabilities: Vec::new(),
        },
        json!({"type":"Hello","protocol_version":1}),
    );
    assert_golden(
        &ServerToClient::HelloAck {
            protocol_version: 1,
            capabilities: Vec::new(),
            success: true,
            error: None,
        },
        json!({"type":"HelloAck","protocol_version":1,"success":true}),
    );
    assert_golden(
        &ServerToClient::HelloAck {
            protocol_version: 1,
            capabilities: Vec::new(),
            success: false,
            error: Some("Update the browser".into()),
        },
        json!({"type":"HelloAck","protocol_version":1,"success":false,"error":"Update the browser"}),
    );
}

#[test]
fn browser_session_subscription_wire_contract() {
    let subscription_id = Uuid::nil();
    let session_id = Uuid::from_u128(1);
    assert_golden(
        &ClientToServer::Subscribe {
            subscription_id,
            session_id,
            replay_after: None,
            resuming: false,
        },
        json!({"type":"Subscribe","subscription_id":subscription_id,"session_id":session_id}),
    );
    assert_golden(
        &ClientToServer::Session {
            subscription_id,
            message: Box::new(ClientToServer::Interrupt),
        },
        json!({"type":"Session","subscription_id":subscription_id,"message":{"type":"Interrupt"}}),
    );
    assert_golden(
        &ServerToClient::Subscribed {
            subscription_id,
            error: None,
        },
        json!({"type":"Subscribed","subscription_id":subscription_id}),
    );
}

#[test]
fn version_rejection_remains_decodable_by_pre_version_launchers() {
    // Frozen legacy rejection decoder: adding a new enum value here would
    // defeat the compatibility test, even if the new launcher understands it.
    #[derive(serde::Deserialize)]
    enum LegacyReason {
        AuthFailed,
        TooManyLaunchers,
        DuplicateLauncher,
    }
    #[derive(serde::Deserialize)]
    struct LegacyAck {
        success: bool,
        fatal: bool,
        error: Option<String>,
        reject_reason: Option<LegacyReason>,
    }
    let current = ServerToLauncher::LauncherRegisterAck {
        protocol_version: Some(1),
        success: false,
        launcher_id: nil(),
        error: Some("Incompatible launcher protocol; update compatible releases".into()),
        fatal: true,
        capabilities: Vec::new(),
        reject_reason: None,
    };
    let old: LegacyAck = serde_json::from_value(serde_json::to_value(current).unwrap()).unwrap();
    assert!(!old.success);
    assert!(old.fatal);
    assert!(old.error.unwrap().contains("update"));
    assert!(old.reject_reason.is_none());
}

#[test]
fn definitive_rejection_is_additive_and_never_cumulatively_acknowledges_inputs() {
    let session_id = Uuid::nil();
    let legacy: ProxyToServer =
        serde_json::from_value(json!({"type":"InputAck","session_id":session_id,"ack_seq":3}))
            .unwrap();
    assert!(matches!(
        legacy,
        ProxyToServer::InputAck {
            ack_seq: 3,
            rejected_seq: None,
            ..
        }
    ));
    let rejected = ProxyToServer::InputAck {
        session_id,
        ack_seq: 0,
        rejected_seq: Some(2),
    };
    let wire = serde_json::to_value(rejected).unwrap();
    assert_eq!(wire["ack_seq"], 0);
    assert_eq!(wire["rejected_seq"], 2);
}
