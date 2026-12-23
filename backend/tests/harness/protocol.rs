//! Cross-endpoint protocol contracts, using real sockets and persistence.
use super::*;
use shared::endpoints::ClientEndpoint;
use shared::{ClientToServer, InputDeliveryStage, PermissionResponseFields, ServerToClient};
use ws_bridge::{
    native_client::{connect, Connection},
    WsEndpoint,
};

async fn receive<E: WsEndpoint>(
    socket: &mut Connection<E>,
    predicate: impl Fn(&E::ServerMsg) -> bool,
) -> E::ServerMsg {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame = socket
                .recv()
                .await
                .expect("socket closed before expected frame")
                .expect("valid protocol frame");
            if predicate(&frame) {
                return frame;
            }
        }
    })
    .await
    .expect("expected frame within timeout")
}

// Multi-threaded like production, so socket handling takes the real
// `block_in_place` hand-off in `run_blocking` rather than running inline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_permission_delivery_and_reconnect_replay() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let fields = test_register_fields();
    let session_id = fields.session_id;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Register(fields.clone()))
        .await
        .unwrap();

    let client_msg_id = uuid::Uuid::new_v4();
    let prompt = serde_json::json!({"type":"user", "message":{"role":"user","content":"inspect the fixture"}});
    browser
        .send(ClientToServer::AgentInput {
            content: prompt.clone(),
            send_mode: None,
            reasoning_effort: None,
            client_msg_id: Some(client_msg_id),
        })
        .await
        .unwrap();
    receive::<ClientEndpoint>(&mut browser, |f| matches!(f, ServerToClient::InputProgress {client_msg_id:id, stage:InputDeliveryStage::ServerReceived, ..} if *id == client_msg_id)).await;
    let input = receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::SequencedInput { .. })
    })
    .await;
    let ServerToProxy::SequencedInput {
        seq,
        content,
        client_msg_id: delivered_id,
        ..
    } = input
    else {
        unreachable!()
    };
    assert_eq!(content, prompt);
    assert_eq!(delivered_id, Some(client_msg_id));
    proxy
        .send(ProxyToServer::InputAck {
            session_id,
            ack_seq: seq,
            rejected_seq: None,
        })
        .await
        .unwrap();
    for stage in [
        InputDeliveryStage::ProxyReceived,
        InputDeliveryStage::AgentAccepted,
    ] {
        proxy
            .send(ProxyToServer::InputProgressAck {
                session_id,
                client_msg_id,
                stage,
                // Only a failure carries a reason; text on a success is dropped.
                message: Some("not shown".into()),
            })
            .await
            .unwrap();
        receive::<ClientEndpoint>(&mut browser, |f| matches!(f, ServerToClient::InputProgress {client_msg_id:id, stage:actual, message: None, ..} if *id == client_msg_id && *actual == stage)).await;
    }

    let request_id = uuid::Uuid::new_v4().to_string();
    let tool_input = serde_json::json!({"command":"pwd"});
    proxy
        .send(ProxyToServer::PermissionRequest {
            request_id: request_id.clone(),
            tool_name: "Bash".into(),
            input: tool_input.clone(),
            permission_suggestions: vec![],
        })
        .await
        .unwrap();
    let permission = receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::PermissionRequest { .. })
    })
    .await;
    let ServerToClient::PermissionRequest {
        request_id: checkpoint,
        input,
        tool_name,
        ..
    } = permission
    else {
        unreachable!()
    };
    assert_eq!(input, tool_input);
    assert_eq!(tool_name, "Bash");
    assert_ne!(checkpoint, request_id);
    browser
        .send(ClientToServer::PermissionResponse(
            PermissionResponseFields {
                request_id: checkpoint,
                allow: true,
                input: Some(tool_input.clone()),
                permissions: vec![],
                reason: None,
            },
        ))
        .await
        .unwrap();
    let decision = receive::<SessionEndpoint>(
        &mut proxy,
        |f| matches!(f, ServerToProxy::PermissionResponse(p) if p.request_id == request_id),
    )
    .await;
    assert!(
        matches!(decision, ServerToProxy::PermissionResponse(p) if p.allow && p.input == Some(tool_input))
    );

    let answer = serde_json::json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"fixture inspected"}]}});
    proxy
        .send(ProxyToServer::SequencedOutput {
            seq: 1,
            content: answer.clone(),
            agent_type: AgentType::Claude,
        })
        .await
        .unwrap();
    let output = receive::<ClientEndpoint>(
        &mut browser,
        |f| matches!(f, ServerToClient::AgentOutput {content, ..} if content == &answer),
    )
    .await;
    let ServerToClient::AgentOutput {
        meta: Some(meta), ..
    } = output
    else {
        panic!("live output requires replay watermark")
    };
    let live_id = meta.message_id.expect("persisted row id");
    let watermark = meta.created_at.expect("persisted timestamp");
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::OutputAck { ack_seq: 1, .. })
    })
    .await;
    browser.close().await.unwrap();

    let result = serde_json::json!({"type":"result","subtype":"success","is_error":false,"result":"done","session_id":session_id.to_string(),"duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0.0});
    // The browser is offline; ack proves persistence before reconnect, without sleeps.
    proxy
        .send(ProxyToServer::SequencedOutput {
            seq: 2,
            content: result.clone(),
            agent_type: AgentType::Claude,
        })
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::OutputAck { ack_seq: 2, .. })
    })
    .await;
    let mut resumed = fields.clone();
    resumed.resuming = true;
    resumed.replay_after = Some(watermark);
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Register(resumed))
        .await
        .unwrap();
    let replay = receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::HistoryBatch { .. })
    })
    .await;
    let ServerToClient::HistoryBatch {
        entries,
        last_created_at,
        ..
    } = replay
    else {
        unreachable!()
    };
    assert_eq!(entries.iter().filter(|e| e.content == result).count(), 1);
    assert!(
        !entries.iter().any(|e| e.content == answer),
        "watermark excludes already seen output"
    );
    assert!(last_created_at.is_some());
    // A full replay of the original answer must carry the exact database
    // identity that was published while the first browser was connected.
    let mut fresh = connect::<ClientEndpoint>(&url).await.unwrap();
    fresh.send(ClientToServer::Register(fields)).await.unwrap();
    let frame = receive::<ClientEndpoint>(&mut fresh, |f| {
        matches!(f, ServerToClient::HistoryBatch { entries, .. } if entries.iter().any(|e| e.content == answer))
    }).await;
    if let ServerToClient::HistoryBatch { entries, .. } = frame {
        let row = entries.iter().find(|e| e.content == answer).unwrap();
        assert_eq!(row.meta.as_ref().and_then(|m| m.message_id), Some(live_id));
    }
}

struct LegacySession;
impl WsEndpoint for LegacySession {
    const PATH: &'static str = "/ws/session";
    type ClientMsg = serde_json::Value;
    type ServerMsg = ServerToProxy;
}

#[tokio::test]
async fn legacy_register_without_capabilities_keeps_control_socket_fallback() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let mut socket = connect::<LegacySession>(&url).await.unwrap();
    // Frozen minimal older wire shape: do not serialize modern RegisterFields.
    socket.send(serde_json::json!({"type":"Register","session_id":uuid::Uuid::new_v4(),"session_name":"legacy-harness","auth_token":null,"working_directory":"/tmp/harness"})).await.unwrap();
    let ack = receive::<LegacySession>(&mut socket, |f| {
        matches!(f, ServerToProxy::RegisterAck { .. })
    })
    .await;
    assert!(matches!(
        ack,
        ServerToProxy::RegisterAck {
            success: true,
            tunnel_data_ticket: None,
            tunnel_sizing: None,
            ..
        }
    ));
}

#[tokio::test]
async fn unacknowledged_input_replays_when_proxy_reconnects() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let mut fields = test_register_fields();
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Register(fields.clone()))
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4();
    browser
        .send(ClientToServer::AgentInput {
            content: serde_json::json!("resume this input"),
            send_mode: None,
            reasoning_effort: None,
            client_msg_id: Some(id),
        })
        .await
        .unwrap();
    let first = receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::SequencedInput { .. })
    })
    .await;
    let ServerToProxy::SequencedInput { seq, content, .. } = first else {
        unreachable!()
    };
    // Disconnect before InputAck: the durable queue must keep the same identity.
    proxy.close().await.unwrap();
    fields.resuming = true;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let replay = receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::SequencedInput { .. })
    })
    .await;
    assert!(
        matches!(replay, ServerToProxy::SequencedInput {seq:actual, content:body, client_msg_id:Some(actual_id), ..} if actual == seq && body == content && actual_id == id)
    );
    proxy
        .send(ProxyToServer::InputAck {
            session_id: fields.session_id,
            ack_seq: seq,
            rejected_seq: None,
        })
        .await
        .unwrap();
}

/// Input sent while the agent is offline: the sender is told it is queued
/// once it is durably stored, and when the agent registers, this scenario's
/// replay delivers it once and the normal acks settle it. Nothing is resent
/// by the browser or the server in between.
#[tokio::test]
async fn offline_input_is_queued_then_replayed_on_registration() {
    use diesel::prelude::*;
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let mut fields = test_register_fields();
    let session_id = fields.session_id;
    // A session whose agent has never connected, owned by the dev user.
    {
        let mut conn = test_pool().get().unwrap();
        let owner: uuid::Uuid = backend::schema::users::table
            .filter(backend::schema::users::email.eq(backend::auth::DEV_USER_EMAIL))
            .select(backend::schema::users::id)
            .first(&mut conn)
            .unwrap();
        diesel::insert_into(backend::schema::sessions::table)
            .values((
                backend::schema::sessions::id.eq(session_id),
                backend::schema::sessions::user_id.eq(owner),
                backend::schema::sessions::session_name.eq("queued harness"),
                backend::schema::sessions::session_key.eq(session_id.to_string()),
                backend::schema::sessions::working_directory.eq(&fields.working_directory),
                backend::schema::sessions::status.eq("disconnected"),
            ))
            .execute(&mut conn)
            .unwrap();
        diesel::insert_into(backend::schema::session_members::table)
            .values(backend::models::NewSessionMember {
                session_id,
                user_id: owner,
                role: "owner".into(),
            })
            .execute(&mut conn)
            .unwrap();
    }
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Register(fields.clone()))
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4();
    browser
        .send(ClientToServer::AgentInput {
            content: serde_json::json!("while you were away"),
            send_mode: None,
            reasoning_effort: None,
            client_msg_id: Some(id),
        })
        .await
        .unwrap();
    receive::<ClientEndpoint>(&mut browser, |f| matches!(f, ServerToClient::InputProgress {client_msg_id, stage: InputDeliveryStage::ServerReceived, queued: true, ..} if *client_msg_id == id)).await;

    fields.resuming = true;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let replay = receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::SequencedInput { .. })
    })
    .await;
    let ServerToProxy::SequencedInput {
        seq,
        client_msg_id: Some(replayed),
        ..
    } = replay
    else {
        panic!("replay carries the input's identity")
    };
    assert_eq!(replayed, id);
    proxy
        .send(ProxyToServer::InputAck {
            session_id,
            ack_seq: seq,
            rejected_seq: None,
        })
        .await
        .unwrap();
    for stage in [
        InputDeliveryStage::ProxyReceived,
        InputDeliveryStage::AgentAccepted,
    ] {
        proxy
            .send(ProxyToServer::InputProgressAck {
                session_id,
                client_msg_id: id,
                stage,
                message: None,
            })
            .await
            .unwrap();
        receive::<ClientEndpoint>(&mut browser, |f| matches!(f, ServerToClient::InputProgress {client_msg_id, stage: actual, queued: false, ..} if *client_msg_id == id && *actual == stage)).await;
    }
    // In this scenario the input arrived once: a heartbeat round trip shows
    // nothing else was queued behind it.
    proxy.send(ProxyToServer::Heartbeat).await.unwrap();
    let next = receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(
            f,
            ServerToProxy::SequencedInput { .. } | ServerToProxy::Heartbeat
        )
    })
    .await;
    assert!(
        matches!(next, ServerToProxy::Heartbeat),
        "replayed twice: {next:?}"
    );
}

/// A proxy's failure reason reaches the browser on the matching input, an
/// absent reason stays absent (the browser falls back to "Delivery failed"),
/// and an ack naming another session is ignored.
#[tokio::test]
async fn failure_reason_reaches_the_matching_input() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let fields = test_register_fields();
    let session_id = fields.session_id;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Register(fields.clone()))
        .await
        .unwrap();
    // The progress snapshot is sent after the server joins this browser to
    // the session. Sending Register only queues a frame on the browser socket;
    // an acknowledgment on the separate proxy socket could otherwise win.
    receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::AgentProgress { .. })
    })
    .await;

    let (with_reason, without_reason) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let failed =
        |session_id, client_msg_id, message: Option<&str>| ProxyToServer::InputProgressAck {
            session_id,
            client_msg_id,
            stage: InputDeliveryStage::Failed,
            message: message.map(str::to_string),
        };

    // Another session's ack is dropped: the next frame for this id is the
    // real one.
    proxy
        .send(failed(
            uuid::Uuid::new_v4(),
            with_reason,
            Some("wrong session"),
        ))
        .await
        .unwrap();
    proxy
        .send(failed(
            session_id,
            with_reason,
            Some("The agent rejected this input\n"),
        ))
        .await
        .unwrap();
    let frame = receive::<ClientEndpoint>(&mut browser, |f| matches!(f, ServerToClient::InputProgress {client_msg_id, ..} if *client_msg_id == with_reason)).await;
    assert!(
        matches!(&frame, ServerToClient::InputProgress {stage: InputDeliveryStage::Failed, message: Some(m), ..} if m == "The agent rejected this input"),
        "{frame:?}"
    );

    proxy
        .send(failed(session_id, without_reason, None))
        .await
        .unwrap();
    let frame = receive::<ClientEndpoint>(&mut browser, |f| matches!(f, ServerToClient::InputProgress {client_msg_id, ..} if *client_msg_id == without_reason)).await;
    assert!(
        matches!(
            frame,
            ServerToClient::InputProgress {
                stage: InputDeliveryStage::Failed,
                message: None,
                ..
            }
        ),
        "{frame:?}"
    );
}

/// Members hear that a session stopped only once its disconnected status is
/// committed, so the refetch the frame triggers reads it; a connection that
/// was already replaced tells no one when it closes.
#[tokio::test]
async fn members_hear_of_a_disconnect_after_it_is_committed() {
    use diesel::prelude::*;
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let mut fields = test_register_fields();
    let session_id = fields.session_id;
    let register = |fields: RegisterFields| {
        let url = url.clone();
        async move {
            let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
            proxy.send(ProxyToServer::Register(fields)).await.unwrap();
            receive::<SessionEndpoint>(&mut proxy, |f| {
                matches!(f, ServerToProxy::RegisterAck { success: true, .. })
            })
            .await;
            proxy
        }
    };
    let status = || -> String {
        backend::schema::sessions::table
            .find(session_id)
            .select(backend::schema::sessions::status)
            .first(&mut test_pool().get().unwrap())
            .unwrap()
    };
    let mut old = register(fields.clone()).await;
    // The owner's dashboard: a user-channel socket with no session.
    let mut dashboard = connect::<ClientEndpoint>(&url).await.unwrap();

    // A newer connection takes over, then the old one closes: stale, so the
    // session stays active and nobody is told.
    fields.resuming = true;
    let mut current = register(fields.clone()).await;
    old.close().await.unwrap();
    current.send(ProxyToServer::Heartbeat).await.unwrap();
    receive::<SessionEndpoint>(&mut current, |f| matches!(f, ServerToProxy::Heartbeat)).await;
    assert_eq!(status(), "active");

    // The current connection closes: the bare frame arrives after the commit.
    current.close().await.unwrap();
    let frame = receive::<ClientEndpoint>(&mut dashboard, |f| {
        matches!(f, ServerToClient::SessionExited { .. })
    })
    .await;
    assert!(
        matches!(frame, ServerToClient::SessionExited {session_id: id, exit_code: None, reason: None} if id == session_id),
        "{frame:?}"
    );
    assert_eq!(status(), "disconnected");
    // Had the stale close told anyone, a second frame would follow.
    let more = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            match dashboard.recv().await {
                Some(Ok(ServerToClient::SessionExited { .. })) => return true,
                Some(Ok(_)) => continue,
                _ => return false,
            }
        }
    })
    .await;
    assert!(
        !matches!(more, Ok(true)),
        "the replaced connection notified"
    );
}

#[tokio::test]
async fn incompatible_proxy_is_rejected_before_session_creation() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    use diesel::prelude::*;
    let url = format!("ws://{}", spawn_test_app().await);
    for version in [0, shared::protocol::PROTOCOL_VERSION + 1, u32::MAX] {
        let mut fields = test_register_fields();
        fields.protocol_version = Some(version);
        let session_id = fields.session_id;
        let mut socket = connect::<SessionEndpoint>(&url).await.unwrap();
        socket.send(ProxyToServer::Register(fields)).await.unwrap();
        let ack = receive::<SessionEndpoint>(&mut socket, |f| {
            matches!(f, ServerToProxy::RegisterAck { .. })
        })
        .await;
        let ServerToProxy::RegisterAck {
            success,
            retryable,
            error,
            protocol_version,
            ..
        } = ack
        else {
            unreachable!()
        };
        assert!(!success);
        assert!(!retryable);
        assert_eq!(protocol_version, Some(shared::protocol::PROTOCOL_VERSION));
        assert!(error.unwrap().contains("Update"));
        let count: i64 = backend::schema::sessions::table
            .find(session_id)
            .count()
            .get_result(&mut test_pool().get().unwrap())
            .unwrap();
        assert_eq!(count, 0, "rejected peers must not create sessions");
    }
}

#[tokio::test]
async fn incompatible_launcher_gets_fatal_actionable_ack() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let mut socket = connect::<shared::LauncherEndpoint>(&url).await.unwrap();
    socket
        .send(shared::LauncherToServer::LauncherRegister {
            daemon_epoch: None,
            protocol_version: Some(shared::protocol::PROTOCOL_VERSION + 1),
            launcher_id: uuid::Uuid::new_v4(),
            launcher_name: "incompatible".into(),
            auth_token: None,
            hostname: "test".into(),
            working_directory: Some("/tmp".into()),
            version: Some("test".into()),
            capabilities: Vec::new(),
        })
        .await
        .unwrap();
    let ack = receive::<shared::LauncherEndpoint>(&mut socket, |f| {
        matches!(f, shared::ServerToLauncher::LauncherRegisterAck { .. })
    })
    .await;
    let shared::ServerToLauncher::LauncherRegisterAck {
        success,
        fatal,
        error,
        reject_reason,
        ..
    } = ack
    else {
        unreachable!()
    };
    assert!(!success);
    assert!(fatal);
    assert!(error.unwrap().contains("Update"));
    assert_eq!(
        reject_reason, None,
        "legacy launchers must decode rejection"
    );
}

#[tokio::test]
async fn incompatible_browser_cannot_register_or_send_pipelined_input() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    use diesel::prelude::*;
    let url = format!("ws://{}", spawn_test_app().await);
    let fields = test_register_fields();
    let session_id = fields.session_id;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Hello {
            protocol_version: u32::MAX,
            capabilities: Vec::new(),
        })
        .await
        .unwrap();
    // Race the server's rejection deliberately. Neither command may dispatch.
    let _ = browser
        .send(ClientToServer::Dashboard {
            request_id: uuid::Uuid::new_v4(),
            request: shared::api::DashboardRequest::RestartLauncher {
                launcher_id: uuid::Uuid::new_v4(),
            },
        })
        .await;
    let _ = browser.send(ClientToServer::Register(fields)).await;
    let _ = browser.send(ClientToServer::AgentInput {
        content: serde_json::json!({"type":"user","message":{"role":"user","content":"must not run"}}),
        send_mode: None, reasoning_effort: None, client_msg_id: Some(uuid::Uuid::new_v4()),
    }).await;
    let ack = receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::HelloAck { .. })
    })
    .await;
    assert!(matches!(
        ack,
        ServerToClient::HelloAck {
            success: false,
            error: Some(_),
            ..
        }
    ));
    // Closure proves all buffered inbound frames have been discarded, avoiding
    // a sleep-based assertion racing a still-running server command handler.
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = browser.recv().await {
            if frame.is_err() {
                break;
            }
        }
    })
    .await
    .unwrap();
    let input_seq: i64 = backend::schema::sessions::table
        .find(session_id)
        .select(backend::schema::sessions::input_seq)
        .first(&mut test_pool().get().unwrap())
        .unwrap();
    assert_eq!(input_seq, 0);
}

#[tokio::test]
async fn browser_hello_accepts_current_and_then_registration() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let fields = test_register_fields();
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Hello {
            protocol_version: shared::protocol::PROTOCOL_VERSION,
            capabilities: vec![shared::protocol::CLIENT_CAPABILITY_SESSION_LIST.to_string()],
        })
        .await
        .unwrap();
    let ack = receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::HelloAck { .. })
    })
    .await;
    assert!(matches!(
        ack,
        ServerToClient::HelloAck {
            success: true,
            error: None,
            ..
        }
    ));
    receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::SessionListChanged)
    })
    .await;
    browser
        .send(ClientToServer::Register(fields))
        .await
        .unwrap();
    receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(f, ServerToClient::AgentProgress { .. })
    })
    .await;
}

/// The attention row for `session` in a pushed snapshot, if the frame is one.
fn pushed_attention(
    frame: &ServerToClient,
    session: uuid::Uuid,
) -> Option<shared::api::SessionAttention> {
    match frame {
        ServerToClient::SessionAttention { sessions } => sessions
            .iter()
            .find(|row| row.session_id == session)
            .cloned(),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attention_is_pushed_on_hello_and_on_change_only_to_capable_browsers() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app_with_attention().await);
    let fields = test_register_fields();
    let session = fields.session_id;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;

    let hello = |capabilities: Vec<&str>| ClientToServer::Hello {
        protocol_version: shared::protocol::PROTOCOL_VERSION,
        capabilities: capabilities.into_iter().map(str::to_string).collect(),
    };
    let mut legacy = connect::<ClientEndpoint>(&url).await.unwrap();
    legacy
        .send(hello(vec![
            shared::protocol::CLIENT_CAPABILITY_SESSION_LIST,
        ]))
        .await
        .unwrap();
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(hello(vec![
            shared::protocol::CLIENT_CAPABILITY_SESSION_ATTENTION,
        ]))
        .await
        .unwrap();

    // Hello earns a snapshot even though nothing has changed.
    let frame =
        receive::<ClientEndpoint>(&mut browser, |f| pushed_attention(f, session).is_some()).await;
    assert!(pushed_attention(&frame, session).unwrap().connected);

    // A change is pushed without any request.
    proxy.close().await.unwrap();
    receive::<ClientEndpoint>(&mut browser, |f| {
        pushed_attention(f, session).is_some_and(|row| !row.connected)
    })
    .await;

    // A browser that did not advertise the capability never sees the frame.
    let legacy_saw_attention = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(frame)) = legacy.recv().await {
            if matches!(frame, ServerToClient::SessionAttention { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(!legacy_saw_attention);
}

#[tokio::test]
async fn browser_subscriptions_isolate_replay_commands_revocation_and_unsubscribe() {
    use backend::schema::{session_members, sessions};
    use diesel::prelude::*;
    use uuid::Uuid;
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let register = |fields: RegisterFields| {
        let url = url.clone();
        async move {
            let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
            proxy.send(ProxyToServer::Register(fields)).await.unwrap();
            receive::<SessionEndpoint>(&mut proxy, |frame| {
                matches!(frame, ServerToProxy::RegisterAck { success: true, .. })
            })
            .await;
            proxy
        }
    };
    let (a, b) = (test_register_fields(), test_register_fields());
    let (a_id, b_id, denied_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut proxy_a = register(a.clone()).await;
    let mut proxy_b = register(b.clone()).await;

    // The dev browser owns A, and edits B on behalf of another owner.
    let editor_id = {
        let mut conn = test_pool().get().unwrap();
        let editor = sessions::table
            .find(b.session_id)
            .select(sessions::user_id)
            .first::<Uuid>(&mut conn)
            .unwrap();
        let owner: Uuid = diesel::insert_into(backend::schema::users::table)
            .values(
                backend::schema::users::email
                    .eq(format!("mux-owner-{}@example.invalid", Uuid::new_v4())),
            )
            .returning(backend::schema::users::id)
            .get_result(&mut conn)
            .unwrap();
        diesel::update(sessions::table.find(b.session_id))
            .set(sessions::user_id.eq(owner))
            .execute(&mut conn)
            .unwrap();
        diesel::update(
            session_members::table
                .filter(session_members::session_id.eq(b.session_id))
                .filter(session_members::user_id.eq(editor)),
        )
        .set(session_members::role.eq("editor"))
        .execute(&mut conn)
        .unwrap();
        diesel::insert_into(session_members::table)
            .values(backend::models::NewSessionMember {
                session_id: b.session_id,
                user_id: owner,
                role: "owner".into(),
            })
            .execute(&mut conn)
            .unwrap();
        editor
    };

    async fn output(
        proxy: &mut ws_bridge::native_client::Connection<SessionEndpoint>,
        seq: u64,
        text: &str,
    ) {
        proxy.send(ProxyToServer::SequencedOutput {
            seq,
            content: serde_json::json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":text}]}}),
            agent_type: AgentType::Claude,
        }).await.unwrap();
        receive::<SessionEndpoint>(
            proxy,
            |frame| matches!(frame, ServerToProxy::OutputAck {ack_seq, ..} if *ack_seq == seq),
        )
        .await;
    }
    output(&mut proxy_a, 1, "history A").await;
    output(&mut proxy_b, 1, "history B").await;

    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    let capability = shared::protocol::CLIENT_CAPABILITY_SESSION_SUBSCRIPTIONS;
    browser
        .send(ClientToServer::Hello {
            protocol_version: shared::protocol::PROTOCOL_VERSION,
            capabilities: vec![capability.into()],
        })
        .await
        .unwrap();
    let hello = receive::<ClientEndpoint>(&mut browser, |frame| {
        matches!(frame, ServerToClient::HelloAck { .. })
    })
    .await;
    assert!(
        matches!(hello, ServerToClient::HelloAck { success: true, capabilities, .. } if capabilities == vec![capability])
    );
    for (subscription_id, session_id) in [
        (a_id, a.session_id),
        (b_id, b.session_id),
        (denied_id, Uuid::new_v4()),
    ] {
        browser
            .send(ClientToServer::Subscribe {
                subscription_id,
                session_id,
                replay_after: None,
                resuming: false,
            })
            .await
            .unwrap();
    }

    // Keep every incoming routed frame visible to the assertion. A predicate
    // filtering the subscription ID would conceal a cross-session leak.
    let mut histories = std::collections::HashMap::new();
    let mut acknowledged = std::collections::HashSet::new();
    let mut denied = false;
    while histories.len() < 2 || !denied {
        match receive::<ClientEndpoint>(&mut browser, |_| true).await {
            ServerToClient::Subscribed {
                subscription_id,
                error,
            } => {
                if subscription_id == denied_id {
                    assert!(error.is_some());
                    denied = true;
                } else {
                    assert!(error.is_none());
                    acknowledged.insert(subscription_id);
                }
            }
            ServerToClient::Session {
                subscription_id,
                message,
            } => {
                assert!(acknowledged.contains(&subscription_id));
                if let ServerToClient::HistoryBatch {
                    entries,
                    last_created_at,
                    ..
                } = *message
                {
                    assert_eq!(entries.len(), 1);
                    let expected = if subscription_id == a_id {
                        "history A"
                    } else {
                        assert_eq!(subscription_id, b_id);
                        "history B"
                    };
                    assert_eq!(
                        entries[0].content["message"]["content"][0]["text"],
                        expected
                    );
                    histories.insert(subscription_id, last_created_at.unwrap());
                }
            }
            _ => {}
        }
    }

    browser
        .send(ClientToServer::Session {
            subscription_id: b_id,
            message: Box::new(ClientToServer::Interrupt),
        })
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy_b, |frame| {
        matches!(frame, ServerToProxy::Interrupt)
    })
    .await;

    // The same subscribed browser loses mutator authority, but keeps read
    // access. The addressed input rejection must reach B's caller.
    let member = session_members::table
        .filter(session_members::session_id.eq(b.session_id))
        .filter(session_members::user_id.eq(editor_id));
    diesel::update(member)
        .set(session_members::role.eq("viewer"))
        .execute(&mut test_pool().get().unwrap())
        .unwrap();
    let denied_input = Uuid::new_v4();
    browser
        .send(ClientToServer::Session {
            subscription_id: b_id,
            message: Box::new(ClientToServer::AgentInput {
                content: serde_json::Value::String("viewer input must stay unsent".into()),
                send_mode: None,
                reasoning_effort: None,
                client_msg_id: Some(denied_input),
            }),
        })
        .await
        .unwrap();
    let result = receive::<ClientEndpoint>(&mut browser, |frame| matches!(frame,
        ServerToClient::Session { subscription_id, message } if *subscription_id == b_id &&
        matches!(message.as_ref(), ServerToClient::InputProgress { client_msg_id, .. } if *client_msg_id == denied_input)
    )).await;
    assert!(
        matches!(result, ServerToClient::Session { message, .. } if matches!(*message,
        ServerToClient::InputProgress { stage: InputDeliveryStage::Failed, .. }))
    );
    output(&mut proxy_b, 2, "viewer B").await;
    receive::<ClientEndpoint>(&mut browser, |frame| {
        matches!(frame,
            ServerToClient::Session { subscription_id, message } if *subscription_id == b_id &&
            matches!(message.as_ref(), ServerToClient::AgentOutput { .. })
        )
    })
    .await;

    // Removing B's membership ends only that stream and withholds new output.
    diesel::delete(member)
        .execute(&mut test_pool().get().unwrap())
        .unwrap();
    output(&mut proxy_b, 3, "revoked B").await;
    loop {
        match receive::<ClientEndpoint>(&mut browser, |_| true).await {
            ServerToClient::SubscriptionEnded {
                subscription_id, ..
            } => {
                assert_eq!(subscription_id, b_id);
                break;
            }
            ServerToClient::Session {
                subscription_id,
                message,
            } if subscription_id == b_id => {
                assert!(!matches!(*message, ServerToClient::AgentOutput { .. }));
            }
            _ => {}
        }
    }

    output(&mut proxy_a, 2, "live A").await;
    let live = receive::<ClientEndpoint>(&mut browser, |frame| {
        matches!(frame,
            ServerToClient::Session { subscription_id, message } if *subscription_id == a_id &&
            matches!(message.as_ref(), ServerToClient::AgentOutput { .. })
        )
    })
    .await;
    let ServerToClient::Session { message, .. } = live else {
        unreachable!()
    };
    let ServerToClient::AgentOutput {
        content,
        meta: Some(meta),
        ..
    } = *message
    else {
        unreachable!()
    };
    assert_eq!(content["message"]["content"][0]["text"], "live A");
    assert_ne!(histories.remove(&a_id), meta.created_at);

    // Unsubscribe A, then use a second denied registration as an ordered
    // processing barrier before publishing. The fresh retry must only
    // replay history after A's own reported cursor.
    browser
        .send(ClientToServer::Unsubscribe {
            subscription_id: a_id,
        })
        .await
        .unwrap();
    browser
        .send(ClientToServer::Subscribe {
            subscription_id: denied_id,
            session_id: Uuid::new_v4(),
            replay_after: None,
            resuming: false,
        })
        .await
        .unwrap();
    receive::<ClientEndpoint>(&mut browser, |frame| matches!(frame, ServerToClient::Subscribed { subscription_id, error: Some(_) } if *subscription_id == denied_id)).await;
    output(&mut proxy_a, 3, "replay A").await;
    let resumed = Uuid::new_v4();
    browser
        .send(ClientToServer::Subscribe {
            subscription_id: resumed,
            session_id: a.session_id,
            replay_after: meta.created_at,
            resuming: true,
        })
        .await
        .unwrap();
    loop {
        if let ServerToClient::Session {
            subscription_id,
            message,
        } = receive::<ClientEndpoint>(&mut browser, |_| true).await
        {
            assert_eq!(
                subscription_id, resumed,
                "closed subscription must not emit frames"
            );
            if let ServerToClient::HistoryBatch { entries, .. } = *message {
                assert_eq!(entries.len(), 1);
                assert_eq!(
                    entries[0].content["message"]["content"][0]["text"],
                    "replay A"
                );
                break;
            }
        }
    }
}

#[tokio::test]
async fn browser_register_skew_uses_legacy_error_frame() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let url = format!("ws://{}", spawn_test_app().await);
    let mut fields = test_register_fields();
    fields.protocol_version = Some(u32::MAX);
    let mut browser = connect::<ClientEndpoint>(&url).await.unwrap();
    browser
        .send(ClientToServer::Register(fields))
        .await
        .unwrap();
    let frame = receive::<ClientEndpoint>(&mut browser, |f| {
        matches!(
            f,
            ServerToClient::Error { .. } | ServerToClient::HelloAck { .. }
        )
    })
    .await;
    assert!(matches!(frame, ServerToClient::Error { message } if message.contains("Update")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_run_prompts_once_for_a_missing_report_before_completing() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    scheduled_run_report_workflow(true).await;
    scheduled_run_report_workflow(false).await;
}

async fn scheduled_run_report_workflow(use_fallback: bool) {
    use backend::schema::{scheduled_task_runs, scheduled_tasks, sessions};
    use diesel::prelude::*;
    use shared::{LauncherEndpoint, LauncherToServer, ServerToLauncher};
    use uuid::Uuid;

    let pool = test_pool();
    let launcher_id = Uuid::new_v4();
    let hostname = format!("scheduled-test-{launcher_id}");
    let task_id = {
        let mut conn = pool.get().unwrap();
        let user = backend::auth::dev_user(&mut conn).unwrap();
        diesel::insert_into(scheduled_tasks::table)
            .values(backend::models::NewScheduledTask {
                user_id: user.id,
                name: "Scheduled drain".into(),
                cron_expression: "0 0 * * *".into(),
                timezone: "UTC".into(),
                hostname: hostname.clone(),
                working_directory: "/tmp".into(),
                prompt: "Reply OK".into(),
                claude_args: backend::models::JsonVec(vec![]),
                agent_type: "codex".into(),
                max_runtime_minutes: 20,
                session_mode: "fresh".into(),
                worktree_mode: "none".into(),
                worktree_branch: None,
                session_name: None,
            })
            .returning(scheduled_tasks::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap()
    };

    let url = format!("ws://{}", spawn_test_app().await);
    let mut launcher = connect::<LauncherEndpoint>(&url).await.unwrap();
    launcher
        .send(LauncherToServer::LauncherRegister {
            daemon_epoch: None,
            protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
            launcher_id,
            launcher_name: "scheduled test".into(),
            auth_token: None,
            hostname,
            working_directory: Some("/tmp".into()),
            version: Some("test".into()),
            capabilities: vec![shared::LAUNCHER_CAPABILITY_HEARTBEAT_ACK.into()],
        })
        .await
        .unwrap();
    receive::<LauncherEndpoint>(&mut launcher, |frame| {
        matches!(
            frame,
            ServerToLauncher::LauncherRegisterAck { success: true, .. }
        )
    })
    .await;

    let mut fields = test_register_fields();
    fields.launcher_id = Some(launcher_id);
    fields.scheduled_task_id = Some(task_id);
    fields.agent_type = AgentType::Codex;
    let session_id = fields.session_id;
    let run_id = Uuid::new_v4();
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy.send(ProxyToServer::Register(fields)).await.unwrap();
    receive::<SessionEndpoint>(&mut proxy, |frame| {
        matches!(frame, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;

    launcher
        .send(LauncherToServer::ScheduledRunStarted {
            report_required: true,
            task_id,
            session_id,
            run_id: Some(run_id),
        })
        .await
        .unwrap();
    let operation_id = Uuid::new_v4();
    let input = if use_fallback {
        LauncherToServer::ApplyScheduledInput {
            operation_id,
            run_id,
            session_id,
            content: "Reply OK".into(),
        }
    } else {
        LauncherToServer::InjectInput {
            session_id,
            content: "Reply OK".into(),
            scheduled_run_id: Some(run_id),
        }
    };
    launcher.send(input.clone()).await.unwrap();
    let ServerToProxy::SequencedInput { seq, content, .. } =
        receive::<SessionEndpoint>(&mut proxy, |frame| {
            matches!(frame, ServerToProxy::SequencedInput { .. })
        })
        .await
    else {
        unreachable!()
    };
    assert!(content
        .as_str()
        .unwrap()
        .contains(&format!("agent-portal schedule report --run {run_id}")));
    if use_fallback {
        let matching_receipt = |frame: &ServerToLauncher| {
            matches!(frame, ServerToLauncher::ScheduledInputReceipt {
                operation_id: id,
                receipt: shared::LauncherInputReceipt::Applied { input_seq },
            } if *id == operation_id && *input_seq == seq)
        };
        receive::<LauncherEndpoint>(&mut launcher, matching_receipt).await;
        launcher.send(input).await.unwrap();
        receive::<LauncherEndpoint>(&mut launcher, matching_receipt).await;
        use backend::schema::pending_inputs;
        assert_eq!(
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(session_id))
                .select(pending_inputs::seq_num)
                .load::<i64>(&mut pool.get().unwrap())
                .unwrap(),
            [seq],
            "replayed operation did not allocate a second sequence",
        );
    }
    let mut echo = shared::PortalMessage::automated_prompt("Reply OK".into()).to_json();
    echo[shared::SCHEDULED_INPUT_SEQUENCE] = seq.into();
    for (seq, content) in [
        (
            1,
            serde_json::json!({"type": "turn.completed", "status": "completed", "turn_id": "old"}),
        ),
        (2, echo),
        (
            3,
            serde_json::json!({"type": "turn.completed", "status": "completed", "turn_id": "current"}),
        ),
    ] {
        proxy
            .send(ProxyToServer::SequencedOutput {
                seq,
                content,
                agent_type: AgentType::Codex,
            })
            .await
            .unwrap();
        receive::<SessionEndpoint>(
            &mut proxy,
            |frame| matches!(frame, ServerToProxy::OutputAck { ack_seq, .. } if *ack_seq == seq),
        )
        .await;
    }
    proxy
        .send(ProxyToServer::InputAck {
            session_id,
            ack_seq: seq,
            rejected_seq: None,
        })
        .await
        .unwrap();

    let ServerToProxy::SequencedInput {
        seq: reminder_seq,
        content,
        ..
    } = receive::<SessionEndpoint>(&mut proxy, |frame| {
        matches!(frame, ServerToProxy::SequencedInput { .. })
    })
    .await
    else {
        unreachable!()
    };
    assert!(content.as_str().unwrap().contains("Do not repeat the task"));
    let mut echo = shared::PortalMessage::automated_prompt("Report the result".into()).to_json();
    echo[shared::SCHEDULED_INPUT_SEQUENCE] = reminder_seq.into();
    let reply = if use_fallback {
        format!("Could not validate the work.\nPORTAL_SCHEDULE_REPORT {run_id} failure")
    } else {
        "No outcome supplied.".into()
    };
    for (seq, content) in [
        (4, echo),
        (
            5,
            serde_json::json!({"type":"item.completed","item":{"type":"agent_message",
            "text":reply}}),
        ),
        (
            6,
            serde_json::json!({"type":"turn.completed","status":"completed","turn_id":"report"}),
        ),
    ] {
        proxy
            .send(ProxyToServer::SequencedOutput {
                seq,
                content,
                agent_type: AgentType::Codex,
            })
            .await
            .unwrap();
        receive::<SessionEndpoint>(
            &mut proxy,
            |frame| matches!(frame, ServerToProxy::OutputAck { ack_seq, .. } if *ack_seq == seq),
        )
        .await;
    }
    proxy
        .send(ProxyToServer::InputAck {
            session_id,
            ack_seq: reminder_seq,
            rejected_seq: None,
        })
        .await
        .unwrap();

    let stop = receive::<LauncherEndpoint>(&mut launcher, |frame| {
        matches!(frame, ServerToLauncher::EndScheduledRun { .. })
    })
    .await;
    assert!(matches!(stop, ServerToLauncher::EndScheduledRun {
        session_id: id,
        run_id: run,
        is_error: false,
        turns: 2,
    } if id == session_id && run == run_id));

    launcher
        .send(LauncherToServer::ScheduledRunCompleted {
            task_id,
            session_id,
            run_id: Some(run_id),
            exit_code: Some(0),
            duration_secs: 6,
            outcome: Some(shared::api::ScheduledRunOutcome::Finished),
            turns: Some(2),
        })
        .await
        .unwrap();
    launcher
        .send(LauncherToServer::LauncherHeartbeat {
            launcher_id,
            running_sessions: vec![],
            uptime_secs: 6,
            system: None,
        })
        .await
        .unwrap();
    receive::<LauncherEndpoint>(&mut launcher, |frame| {
        matches!(frame, ServerToLauncher::LauncherHeartbeatAck)
    })
    .await;

    let mut conn = pool.get().unwrap();
    let record = scheduled_task_runs::table
        .find(run_id)
        .select((
            scheduled_task_runs::outcome,
            scheduled_task_runs::turns,
            scheduled_task_runs::duration_secs,
            scheduled_task_runs::report_summary,
        ))
        .first::<(Option<String>, Option<i32>, Option<i64>, Option<String>)>(&mut conn)
        .unwrap();
    let outcome = if use_fallback {
        "errored"
    } else {
        "missing_report"
    };
    assert_eq!(
        record,
        (
            Some(outcome.to_string()),
            Some(2),
            Some(6),
            use_fallback.then(|| "Could not validate the work.".to_string()),
        )
    );
    assert_eq!(
        sessions::table
            .find(session_id)
            .count()
            .get_result::<i64>(&mut conn)
            .unwrap(),
        1,
        "unsuccessful fresh transcripts remain available for investigation"
    );
    diesel::delete(sessions::table.find(session_id))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(scheduled_tasks::table.find(task_id))
        .execute(&mut conn)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_launch_receipt_resolves_lost_response_and_a_replaced_daemon() {
    use shared::{DurableLaunchResult, LauncherEndpoint, LauncherToServer, ServerToLauncher};
    use uuid::Uuid;

    if std::env::var("DATABASE_URL").is_err() {
        return;
    }

    let launcher_id = Uuid::new_v4();
    let hostname = format!("launch-receipt-{launcher_id}");
    let register = |url: String, daemon_epoch| {
        let hostname = hostname.clone();
        async move {
            let mut launcher = connect::<LauncherEndpoint>(&url).await.unwrap();
            launcher
                .send(LauncherToServer::LauncherRegister {
                    daemon_epoch: Some(daemon_epoch),
                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                    launcher_id,
                    launcher_name: "launch receipt test".into(),
                    auth_token: None,
                    hostname,
                    working_directory: Some("/tmp".into()),
                    version: Some("test".into()),
                    capabilities: Vec::new(),
                })
                .await
                .unwrap();
            receive::<LauncherEndpoint>(&mut launcher, |frame| {
                matches!(
                    frame,
                    ServerToLauncher::LauncherRegisterAck { success: true, .. }
                )
            })
            .await;
            launcher
        }
    };
    let request = |request_id| LauncherToServer::RequestLaunch {
        durable: true,
        request_id,
        working_directory: "/tmp".into(),
        session_name: Some("scheduled test".into()),
        claude_args: Vec::new(),
        agent_type: AgentType::Codex,
        scheduled_task_id: None,
        last_session_id: None,
        continuation_id: None,
        worktree: shared::WorktreeMode::None,
    };
    let daemon_epoch = Uuid::new_v4();
    let request_id = Uuid::new_v4();
    let fired_session = Uuid::new_v4();
    let url = format!("ws://{}", spawn_test_app().await);
    let mut launcher = register(url, daemon_epoch).await;
    launcher.send(request(request_id)).await.unwrap();
    receive::<LauncherEndpoint>(&mut launcher, |frame| {
        matches!(frame, ServerToLauncher::LaunchSession { request_id: id, launch_epoch: Some(epoch), .. }
            if *id == request_id && *epoch == daemon_epoch)
    })
    .await;
    launcher
        .send(LauncherToServer::LaunchSessionResult {
            durable: true,
            request_id,
            success: true,
            session_id: Some(fired_session),
            pid: None,
            error: None,
        })
        .await
        .unwrap();

    // Waiting for a later dispatch proves the result was processed, without
    // relying on elapsed time or the first socket retaining its receipt.
    let interrupted = Uuid::new_v4();
    launcher.send(request(interrupted)).await.unwrap();
    receive::<LauncherEndpoint>(&mut launcher, |frame| {
        matches!(frame, ServerToLauncher::LaunchSession { request_id, .. } if *request_id == interrupted)
    })
    .await;
    launcher.close().await.unwrap();

    let after_restart = format!("ws://{}", spawn_test_app().await);
    let mut replacement = register(after_restart, Uuid::new_v4()).await;
    for (id, expected) in [
        (
            request_id,
            DurableLaunchResult::Spawned {
                session_id: fired_session,
            },
        ),
        (interrupted, DurableLaunchResult::Failed),
    ] {
        replacement.send(request(id)).await.unwrap();
        let frame = receive::<LauncherEndpoint>(&mut replacement, |frame| {
            matches!(frame, ServerToLauncher::LaunchOperationReceipt { request_id, .. }
                | ServerToLauncher::LaunchSession { request_id, .. } if *request_id == id)
        })
        .await;
        assert!(
            matches!(
                frame, ServerToLauncher::LaunchOperationReceipt { result, .. } if result == expected
            ),
            "a resolved launch must never dispatch again"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuation_receipt_replays_after_lost_ack_without_requeueing_input() {
    use backend::schema::{pending_inputs, session_continuations, sessions};
    use diesel::prelude::*;
    use shared::{LauncherEndpoint, LauncherInputReceipt, LauncherToServer, ServerToLauncher};
    use uuid::Uuid;

    if std::env::var("DATABASE_URL").is_err() {
        return;
    }

    let launcher_id = Uuid::new_v4();
    let hostname = format!("continuation-test-{launcher_id}");
    let register = |url: String| {
        let hostname = hostname.clone();
        async move {
            let mut launcher = connect::<LauncherEndpoint>(&url).await.unwrap();
            launcher
                .send(LauncherToServer::LauncherRegister {
                    daemon_epoch: None,
                    protocol_version: Some(shared::protocol::PROTOCOL_VERSION),
                    launcher_id,
                    launcher_name: "continuation test".into(),
                    auth_token: None,
                    hostname,
                    working_directory: Some("/tmp".into()),
                    version: Some("test".into()),
                    capabilities: Vec::new(),
                })
                .await
                .unwrap();
            let ack = receive::<LauncherEndpoint>(&mut launcher, |frame| {
                matches!(
                    frame,
                    ServerToLauncher::LauncherRegisterAck { success: true, .. }
                )
            })
            .await;
            assert!(matches!(
                ack, ServerToLauncher::LauncherRegisterAck { capabilities, .. }
                    if capabilities.iter().any(|cap| cap == shared::SERVER_CAPABILITY_CONTINUATION_RECEIPTS)
            ));
            launcher
        }
    };

    let url = format!("ws://{}", spawn_test_app().await);
    let mut launcher = register(url.clone()).await;
    let mut fields = test_register_fields();
    fields.launcher_id = Some(launcher_id);
    let session_id = fields.session_id;
    let mut proxy = connect::<SessionEndpoint>(&url).await.unwrap();
    proxy
        .send(ProxyToServer::Register(fields.clone()))
        .await
        .unwrap();
    receive::<SessionEndpoint>(&mut proxy, |frame| {
        matches!(frame, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let add_continuation = |status: &str| {
        let mut conn = test_pool().get().unwrap();
        let user_id = backend::auth::dev_user(&mut conn).unwrap().id;
        diesel::insert_into(session_continuations::table)
            .values(backend::models::NewSessionContinuation {
                session_id,
                user_id,
                launcher_id,
                reset_at: chrono::Utc::now() - chrono::Duration::minutes(1),
                prompt: "Reply once from the stored continuation".into(),
                status: status.into(),
                source_message: None,
                reason: shared::CONTINUATION_REASON_LIMIT.into(),
            })
            .returning(session_continuations::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap()
    };
    let cancelled = add_continuation("dropped");
    launcher
        .send(LauncherToServer::ApplyContinuation {
            continuation_id: cancelled,
            session_id,
        })
        .await
        .unwrap();
    receive::<LauncherEndpoint>(&mut launcher, |frame| {
        matches!(frame, ServerToLauncher::ContinuationReceipt {
            continuation_id, receipt: LauncherInputReceipt::Rejected,
        } if *continuation_id == cancelled)
    })
    .await;

    let continuation_id = add_continuation("scheduled");
    let apply = LauncherToServer::ApplyContinuation {
        continuation_id,
        session_id,
    };
    launcher.send(apply.clone()).await.unwrap();
    let delivered = receive::<SessionEndpoint>(&mut proxy, |frame| {
        matches!(frame, ServerToProxy::SequencedInput { .. })
    })
    .await;
    let ServerToProxy::SequencedInput { seq, content, .. } = delivered else {
        unreachable!()
    };
    assert!(content
        .to_string()
        .contains("Reply once from the stored continuation"));
    assert_eq!(seq, 1, "the cancelled continuation allocated no sequence");

    // The queue commit succeeded, but the launcher did not consume its receipt.
    // Retry with the original proxy still connected, then with a new AppState
    // that has discarded every in-memory delivery claim.
    launcher.close().await.unwrap();
    let mut retry = register(url).await;
    retry.send(apply.clone()).await.unwrap();
    receive::<LauncherEndpoint>(&mut retry, |frame| {
        matches!(frame, ServerToLauncher::ContinuationReceipt {
            continuation_id: seen, receipt: LauncherInputReceipt::Applied { input_seq },
        } if *seen == continuation_id && *input_seq == seq)
    })
    .await;
    let duplicate = tokio::time::timeout(Duration::from_millis(150), async {
        while let Some(frame) = proxy.recv().await {
            if matches!(frame, Ok(ServerToProxy::SequencedInput { .. })) {
                return true;
            }
        }
        false
    })
    .await;
    assert!(!matches!(duplicate, Ok(true)), "duplicate live agent input");
    retry.close().await.unwrap();

    let replacement_url = format!("ws://{}", spawn_test_app().await);
    let mut replacement = register(replacement_url.clone()).await;
    replacement.send(apply).await.unwrap();
    receive::<LauncherEndpoint>(&mut replacement, |frame| {
        matches!(frame, ServerToLauncher::ContinuationReceipt {
            continuation_id: seen, receipt: LauncherInputReceipt::Applied { input_seq },
        } if *seen == continuation_id && *input_seq == seq)
    })
    .await;

    let mut conn = test_pool().get().unwrap();
    assert_eq!(
        pending_inputs::table
            .filter(pending_inputs::session_id.eq(session_id))
            .select(pending_inputs::seq_num)
            .load::<i64>(&mut conn)
            .unwrap(),
        [seq],
    );
    assert_eq!(
        sessions::table
            .find(session_id)
            .select(sessions::input_seq)
            .first::<i64>(&mut conn)
            .unwrap(),
        seq,
    );
    drop(conn);

    let offline_id = add_continuation("scheduled");
    replacement
        .send(LauncherToServer::ApplyContinuation {
            continuation_id: offline_id,
            session_id,
        })
        .await
        .unwrap();
    receive::<LauncherEndpoint>(&mut replacement, |frame| {
        matches!(frame, ServerToLauncher::ContinuationReceipt {
            continuation_id, receipt: LauncherInputReceipt::Applied { input_seq },
        } if *continuation_id == offline_id && *input_seq == seq + 1)
    })
    .await;

    fields.resuming = true;
    let mut resumed = connect::<SessionEndpoint>(&replacement_url).await.unwrap();
    resumed.send(ProxyToServer::Register(fields)).await.unwrap();
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let frame = receive::<SessionEndpoint>(&mut resumed, |frame| {
            matches!(frame, ServerToProxy::SequencedInput { .. })
        })
        .await;
        if let ServerToProxy::SequencedInput {
            seq, client_msg_id, ..
        } = frame
        {
            seen.push((seq, client_msg_id));
        }
    }
    assert_eq!(
        seen,
        [(seq, Some(continuation_id)), (seq + 1, Some(offline_id))]
    );
    let extra = tokio::time::timeout(Duration::from_millis(150), async {
        while let Some(frame) = resumed.recv().await {
            if matches!(frame, Ok(ServerToProxy::SequencedInput { .. })) {
                return true;
            }
        }
        false
    })
    .await;
    assert!(
        !matches!(extra, Ok(true)),
        "offline input must replay only from Postgres"
    );

    diesel::delete(sessions::table.find(session_id))
        .execute(&mut test_pool().get().unwrap())
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_attachment_stream_waits_for_workspace_commit() {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let addr = spawn_test_app().await;
    let fields = test_register_fields();
    let target = fields.session_id;
    let mut proxy = connect::<SessionEndpoint>(&format!("ws://{addr}"))
        .await
        .unwrap();
    proxy.send(ProxyToServer::Register(fields)).await.unwrap();
    receive::<SessionEndpoint>(&mut proxy, |frame| {
        matches!(frame, ServerToProxy::RegisterAck { success: true, .. })
    })
    .await;
    let payload: Vec<u8> = (0..=255)
        .cycle()
        .take(shared::protocol::UPLOAD_CHUNK_SIZE + 19)
        .collect();
    let digest = format!("{:x}", Sha256::digest(&payload));
    let request = reqwest::Client::new()
        .post(format!(
            "http://{addr}/api/agent/sessions/{target}/attachments?filename=example.bin"
        ))
        .header("x-portal-sha256", &digest)
        .header("content-type", "application/octet-stream")
        .body(payload.clone());
    let pending = tokio::spawn(request.send());
    let ServerToProxy::FileUploadStart(start) = receive::<SessionEndpoint>(&mut proxy, |f| {
        matches!(f, ServerToProxy::FileUploadStart(_))
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(start.sha256.as_deref(), Some(digest.as_str()));
    assert_eq!(start.total_size, payload.len() as u64);
    assert_eq!(start.total_chunks, 2);
    let mut received = Vec::new();
    for index in 0..start.total_chunks {
        let ServerToProxy::FileUploadChunk(chunk) = receive::<SessionEndpoint>(&mut proxy, |f| {
            matches!(f, ServerToProxy::FileUploadChunk(_))
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(chunk.upload_id, start.upload_id);
        assert_eq!(chunk.chunk_index, index);
        received.extend(
            base64::engine::general_purpose::STANDARD
                .decode(chunk.data)
                .unwrap(),
        );
    }
    assert_eq!(received, payload);
    assert!(!pending.is_finished());
    proxy
        .send(ProxyToServer::FileUploadResult(
            shared::FileUploadResultFields {
                upload_id: start.upload_id,
                success: true,
                error: None,
                path: None,
            },
        ))
        .await
        .unwrap();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<String>().await.unwrap(), start.filename);
}
