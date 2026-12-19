use super::*;
use crate::models::NewSessionMember;
use crate::schema::session_members;
use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

fn send(
    state: &AppState,
    tx: &WebClientSender,
    user_id: Uuid,
    session: Uuid,
    uploads: &mut HashMap<String, PendingUpload>,
    message: ClientToServer,
) {
    let ctx = WebClientCtx {
        app_state: state,
        session_manager: &state.session_manager,
        db_pool: &state.db_pool,
        tx,
        user_id,
        initial_replay_limit: 0,
        browser_consent_until: None,
    };
    handle_web_client_message(
        message,
        ctx,
        &mut Some(SessionId::from(session.to_string())),
        &mut Some(session),
        uploads,
        &mut None,
    );
}

#[test]
fn managed_decisions_require_home_browser_credentials_and_enabled_server() {
    let Some(pool) = shared_pool() else { return };
    let mut conn = pool.get().unwrap();
    let owner = insert_user(&mut conn, "checkpoint-actor");
    let session = insert_session(&mut conn, owner.id, "checkpoint-browser");
    let mut state = test_app_state(pool);
    for (expiry, enabled) in [(None, true), (Some(i64::MAX), false), (Some(0), true)] {
        state.managed_human_checkpoints = enabled;
        let (tx, mut rx) = super::super::session_manager::conn_channel(8);
        let ctx = WebClientCtx {
            app_state: &state,
            session_manager: &state.session_manager,
            db_pool: &state.db_pool,
            tx: &tx,
            user_id: owner.id,
            initial_replay_limit: 0,
            browser_consent_until: expiry,
        };
        handle_web_client_message(
            ClientToServer::ManagedPermissionResponse {
                request_id: Uuid::new_v4().to_string(),
                decision: shared::HumanDecision::Allow,
            },
            ctx,
            &mut Some(SessionId::from(session.id.to_string())),
            &mut Some(session.id),
            &mut HashMap::new(),
            &mut None,
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::Error {message} if message.contains("signed-in browser"))
        );
    }
}

fn start(upload_id: &str) -> ClientToServer {
    ClientToServer::FileUploadStart(shared::FileUploadStartFields {
        upload_id: upload_id.into(),
        filename: "notes.txt".into(),
        content_type: "text/plain".into(),
        total_chunks: 2,
        total_size: 10,
        disposition: shared::FileUploadDisposition::Workspace,
    })
}

fn chunk(upload_id: &str) -> ClientToServer {
    ClientToServer::FileUploadChunk(shared::FileUploadChunkFields {
        upload_id: upload_id.into(),
        chunk_index: 0,
        data: "aGVsbG8=".into(),
    })
}

fn upload_failure(message: ServerToClient) -> (String, Option<String>) {
    match message {
        ServerToClient::FileUploadResult(result) => {
            assert!(!result.success);
            (result.upload_id, result.error)
        }
        other => panic!("expected an upload failure, got {other:?}"),
    }
}

fn refusal(message: ServerToClient) -> String {
    match message {
        ServerToClient::Error { message } => message,
        other => panic!("expected an error, got {other:?}"),
    }
}

/// A member demoted to viewer gets an answer for every refused mutation,
/// on their own socket only, and a refused chunk drops only their own
/// upload.
#[test]
fn demoted_member_gets_a_reply_for_every_refused_mutation() {
    let Some(pool) = shared_pool() else { return };
    let state = test_app_state(pool);
    let mut conn = state.conn().unwrap();
    let owner = insert_user(&mut conn, "viewer-reject-owner");
    let editor = insert_user(&mut conn, "viewer-reject-editor");
    let session = insert_session(&mut conn, owner.id, "viewer-reject");
    diesel::insert_into(session_members::table)
        .values(NewSessionMember {
            session_id: session.id,
            user_id: editor.id,
            role: "editor".into(),
        })
        .execute(&mut conn)
        .unwrap();
    let (proxy_tx, mut proxy_rx) = super::super::conn_channel(64);
    state.session_manager.register_session(
        SessionId::from(session.id.to_string()),
        proxy_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    let (tx, mut rx) = super::super::conn_channel(64);
    let (owner_tx, mut owner_rx) = super::super::conn_channel(64);
    state
        .session_manager
        .add_web_client(SessionId::from(session.id.to_string()), owner_tx);
    let mut uploads = HashMap::new();
    // Another member's connection, holding an upload with the same id.
    let mut owner_uploads = HashMap::new();
    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        start("u1"),
    );
    send(
        &state,
        &tx,
        owner.id,
        session.id,
        &mut owner_uploads,
        start("u1"),
    );
    assert!(uploads.contains_key("u1") && owner_uploads.contains_key("u1"));
    while proxy_rx.try_recv().is_ok() {}

    diesel::update(session_members::table)
        .filter(session_members::session_id.eq(session.id))
        .filter(session_members::user_id.eq(editor.id))
        .set(session_members::role.eq("viewer"))
        .execute(&mut conn)
        .unwrap();

    // Mid-upload: the partial upload is dropped and answered once.
    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        chunk("u1"),
    );
    assert_eq!(
        upload_failure(rx.try_recv().unwrap()),
        ("u1".into(), Some("permission denied".into()))
    );
    assert!(uploads.is_empty());
    assert!(owner_uploads.contains_key("u1"));
    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        chunk("u1"),
    );
    // A guessed id names nothing on this connection: nothing to answer.
    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        chunk("someone-else"),
    );
    assert!(rx.try_recv().is_err());

    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        start("u2"),
    );
    assert_eq!(upload_failure(rx.try_recv().unwrap()).0, "u2");

    let answer = ClientToServer::PermissionResponse(shared::PermissionResponseFields {
        request_id: "r1".into(),
        allow: true,
        input: None,
        permissions: Vec::new(),
        reason: None,
    });
    send(&state, &tx, editor.id, session.id, &mut uploads, answer);
    assert!(refusal(rx.try_recv().unwrap()).contains("answer permission requests"));

    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        ClientToServer::Interrupt,
    );
    assert!(refusal(rx.try_recv().unwrap()).contains("stop the agent"));

    let continuation_id = Uuid::new_v4();
    send(
        &state,
        &tx,
        editor.id,
        session.id,
        &mut uploads,
        ClientToServer::ScheduleLimitContinuation { continuation_id },
    );
    match rx.try_recv().unwrap() {
        ServerToClient::ContinuationStatus {
            continuation_id: id,
            status,
            ..
        } => assert_eq!((id, status.as_str()), (continuation_id, "failed")),
        other => panic!("expected a continuation status, got {other:?}"),
    }
    assert!(refusal(rx.try_recv().unwrap()).contains("schedule a continuation"));

    // Nothing reached the agent, and no other member heard about it.
    assert!(proxy_rx.try_recv().is_err());
    assert!(owner_rx.try_recv().is_err());
}
