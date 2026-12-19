use super::*;
use crate::handlers::secrets::tests::Database;
use crate::secrets::redaction::{RedactionRuntime, MASK};
use shared::api::SecretValue;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_redaction_waits_for_pool_and_still_rejects_stale_rules() {
    use axum::{extract::ws::WebSocketUpgrade, routing::get, Router};
    use std::time::Duration;

    let Some(db) = Database::new() else {
        return;
    };
    let state = Arc::new(crate::test_support::test_app_state(db.pool.clone()));
    let viewer = Uuid::new_v4();
    let socket_state = state.clone();
    let router = Router::new().route(
        "/ws",
        get(move |ws: WebSocketUpgrade| {
            let state = socket_state.clone();
            async move {
                ws.on_upgrade(move |socket| {
                    handle_web_client_socket(socket, state, viewer, None, None)
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (mut browser, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();

    let deadline = Duration::from_secs(5);
    for expected in ["SessionProgressReset", "ServiceStatsUpdate"] {
        let frame = tokio::time::timeout(deadline, browser.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()["type"],
            expected
        );
    }

    let held: Vec<_> = (0..db.pool.max_size())
        .map(|_| db.pool.get().unwrap())
        .collect();
    let diagnostic = || ServerToClient::Error {
        message: "queued during checkout pressure".into(),
    };
    state
        .session_manager
        .broadcast_to_user(&viewer, diagnostic());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), browser.next())
            .await
            .is_err(),
        "the socket should wait for a checkout"
    );
    drop(held);

    let frame = tokio::time::timeout(deadline, browser.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<ServerToClient>(frame.to_text().unwrap()).unwrap(),
        ServerToClient::Error { message } if message == "queued during checkout pressure"
    ));

    use crate::schema::secrets_generation as generation;
    diesel::update(generation::table.find(1i16))
        .set(generation::generation.eq(1i64))
        .execute(&mut db.pool.get().unwrap())
        .unwrap();
    state
        .session_manager
        .broadcast_to_user(&viewer, diagnostic());
    let next = tokio::time::timeout(deadline, browser.next())
        .await
        .expect("the socket must fail closed without current rules");
    assert!(!matches!(next, Some(Ok(frame)) if frame.is_text()));
    server.abort();
}

#[test]
fn outbound_uses_verified_owner_and_viewer_but_never_nested_agent_session_ids() {
    let Some(db) = Database::new() else {
        return;
    };
    let mut conn = db.pool.get().unwrap();
    let owner = crate::test_support::insert_user(&mut conn, "ws-owner");
    let viewer = crate::test_support::insert_user(&mut conn, "ws-viewer");
    let third = crate::test_support::insert_user(&mut conn, "ws-unrelated");
    let session = crate::test_support::insert_session(&mut conn, owner.id, "owner session");
    let other_session =
        crate::test_support::insert_session(&mut conn, third.id, "unrelated session");
    use crate::schema::secrets_generation as generation;
    let organization = generation::table
        .find(1i16)
        .select(generation::organization_id)
        .first::<Uuid>(&mut conn)
        .unwrap();
    diesel::update(generation::table.find(1i16))
        .set(generation::generation.eq(1i64))
        .execute(&mut conn)
        .unwrap();
    let runtime = RedactionRuntime::new();
    runtime
        .install(
            organization,
            1,
            vec![
                (Uuid::new_v4(), SecretValue("a".into()), Some(owner.id)),
                (
                    Uuid::new_v4(),
                    SecretValue("VIEWER_77".into()),
                    Some(viewer.id),
                ),
                (
                    Uuid::new_v4(),
                    SecretValue("THIRD_99".into()),
                    Some(third.id),
                ),
            ],
        )
        .unwrap();
    drop(conn);
    let frame = || ServerToClient::AgentOutput {
        content: serde_json::json!({"type":"assistant","uuid":"a-provider-id","session_id":other_session.id,"message":{"role":"assistant","content":[{"type":"text","text":"a VIEWER_77 THIRD_99"}]}}),
        agent_type: shared::AgentType::Claude,
        meta: Some(shared::PortalMeta {
            message_id: Some(session.id),
            created_at: Some("2026-11-10T01:02:03.000004".into()),
            ..Default::default()
        }),
    };
    let ServerToClient::AgentOutput { content, meta, .. } =
        sanitize_outbound(&db.pool, viewer.id, Some(session.id), frame()).unwrap()
    else {
        panic!("typed transport changed");
    };
    assert_eq!(content["type"], "assistant");
    assert_eq!(content["uuid"], "a-provider-id");
    assert_eq!(content["session_id"], other_session.id.to_string());
    assert_eq!(content["message"]["role"], "assistant");
    let text = content["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with(MASK));
    assert!(!text.contains("VIEWER_77"));
    assert!(text.contains("THIRD_99"));
    assert_eq!(meta.as_ref().and_then(|m| m.message_id), Some(session.id));
    assert_eq!(
        meta.unwrap().created_at.as_deref(),
        Some("2026-11-10T01:02:03.000004")
    );
    let ServerToClient::AgentOutput { content, .. } =
        sanitize_outbound(&db.pool, viewer.id, None, frame()).unwrap()
    else {
        panic!("typed transport changed");
    };
    let text = content["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("a "));
    assert!(text.contains("THIRD_99"));
    let update = ServerToClient::SessionUpdate {
        session_id: session.id,
        git_branch: Some("a VIEWER_77 THIRD_99".into()),
        pr_url: None,
        repo_url: None,
        open_prs: vec![],
    };
    let ServerToClient::SessionUpdate {
        session_id,
        git_branch,
        ..
    } = sanitize_outbound(&db.pool, viewer.id, Some(other_session.id), update).unwrap()
    else {
        panic!("typed transport changed");
    };
    assert_eq!(session_id, session.id);
    let branch = git_branch.unwrap();
    assert!(branch.starts_with(MASK));
    assert!(!branch.contains("VIEWER_77"));
    assert!(branch.contains("THIRD_99"));
}
