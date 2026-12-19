use super::*;
use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

fn frames(
    rx: &mut crate::handlers::websocket::ConnReceiver<ServerToClient>,
) -> Vec<ServerToClient> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// The owner's dashboard learns which session failed to launch even when
/// the launcher doesn't name it, and why a session's agent exited. After a
/// failed launch's status update its other current members learn only
/// that it stopped; a removed member learns nothing. An exit tells members
/// nothing here (the proxy disconnect does, once committed).
#[test]
fn owner_gets_why_members_get_a_bare_invalidation() {
    use crate::models::NewSessionMember;
    use crate::schema::session_members;
    let Some(pool) = shared_pool() else { return };
    let state = test_app_state(pool);
    let mut conn = state.conn().unwrap();
    let owner = insert_user(&mut conn, "launch-relay-owner");
    let editor = insert_user(&mut conn, "launch-relay-editor");
    let viewer = insert_user(&mut conn, "launch-relay-viewer");
    let removed = insert_user(&mut conn, "launch-relay-removed");
    let session = insert_session(&mut conn, owner.id, "launch-relay");
    for (user, role) in [
        (owner.id, "owner"),
        (editor.id, "editor"),
        (viewer.id, "viewer"),
        (removed.id, "viewer"),
    ] {
        diesel::insert_into(session_members::table)
            .values(NewSessionMember {
                session_id: session.id,
                user_id: user,
                role: role.into(),
            })
            .execute(&mut conn)
            .unwrap();
    }
    diesel::delete(
        session_members::table
            .filter(session_members::session_id.eq(session.id))
            .filter(session_members::user_id.eq(removed.id)),
    )
    .execute(&mut conn)
    .unwrap();
    let channel = |user: Uuid| {
        let (tx, rx) = super::super::conn_channel(16);
        state.session_manager.add_user_client(user, tx);
        rx
    };
    let (mut rx, mut editor_rx, mut viewer_rx, mut removed_rx) = (
        channel(owner.id),
        channel(editor.id),
        channel(viewer.id),
        channel(removed.id),
    );
    let bare = ServerToClient::SessionExited {
        session_id: session.id,
        exit_code: None,
        reason: None,
    };
    // A member's frames, as JSON, carry nothing about why.
    let assert_bare = |member: &mut crate::handlers::websocket::ConnReceiver<ServerToClient>| {
        let received = frames(member);
        assert_eq!(received.len(), 1, "{received:?}");
        let wire = serde_json::to_string(&received[0]).unwrap();
        assert_eq!(wire, serde_json::to_string(&bare).unwrap());
        assert!(
            !wire.contains("secret") && !wire.contains("reason"),
            "{wire}"
        );
    };

    let request_id = Uuid::new_v4();
    state
        .session_manager
        .register_launch_session(request_id, session.id);
    handle_launcher_message(
        LauncherToServer::LaunchSessionResult {
            durable: false,
            request_id,
            success: false,
            session_id: None,
            pid: None,
            error: Some("/home/alice/secret: does not exist".into()),
        },
        Uuid::new_v4(),
        owner.id,
        0,
        None,
        None,
        &state,
    );
    let owner_frames = frames(&mut rx);
    assert!(
        matches!(owner_frames.as_slice(), [ServerToClient::LaunchSessionResult {success: false, session_id: Some(id), error: Some(e), ..}] if *id == session.id && e.contains("secret")),
        "{owner_frames:?}"
    );
    assert_bare(&mut editor_rx);
    assert_bare(&mut viewer_rx);
    assert!(frames(&mut removed_rx).is_empty());

    handle_launcher_message(
        LauncherToServer::SessionExited {
            session_id: session.id,
            exit_code: Some(1),
            reason: shared::SessionExitReason::CrashedEarly,
            scheduled_run_id: None,
        },
        Uuid::new_v4(),
        owner.id,
        0,
        None,
        None,
        &state,
    );
    let owner_frames = frames(&mut rx);
    assert!(
        matches!(owner_frames.as_slice(), [ServerToClient::SessionExited {session_id, exit_code: Some(1), reason: Some(shared::SessionExitReason::CrashedEarly)}] if *session_id == session.id),
        "{owner_frames:?}"
    );
    // The launcher's exit report can beat the proxy's disconnect, so it
    // tells members nothing: they hear once the status is committed.
    assert!(frames(&mut editor_rx).is_empty());
    assert!(frames(&mut viewer_rx).is_empty());
    assert!(frames(&mut removed_rx).is_empty());
}
