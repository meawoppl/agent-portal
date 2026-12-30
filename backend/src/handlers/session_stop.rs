//! Shared stop operation; callers retain their own authorization/policy checks.
use crate::{handlers::websocket::SessionManager, models::Session};
use diesel::{PgConnection, QueryResult};

/// Persist the desired state before touching the live process: heartbeat
/// reconciliation restarts unpaused sessions missing from the running set.
/// A failed write must therefore leave the process alone. Missing live peers
/// are fine: the durable do-not-relaunch state makes stopping idempotent.
pub(crate) fn persist_and_stop(
    conn: &mut PgConnection,
    manager: &SessionManager,
    session: &Session,
) -> QueryResult<()> {
    if super::shared_dispatch::pause_connected_shared_worker(conn, manager, session.id)? {
        return Ok(());
    }
    crate::db::session_lifecycle::pause(conn, session.id)?;
    manager.disconnect_session(session.id);
    manager.stop_session_on_launcher(
        session.id,
        session.launcher_id,
        Some(session.working_directory.clone()),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{insert_session, insert_user, shared_pool};
    use diesel::prelude::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn stop_handler_admits_editor_and_owner_but_never_stops_for_viewer() {
        use crate::{
            auth::CurrentUserId,
            errors::AppError,
            models::NewSessionMember,
            schema::{session_members, sessions, users},
            test_support::test_app_state,
        };
        use axum::{
            extract::{Path, State},
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
        };
        use std::sync::Arc;

        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "stop-role-owner");
        let editor = insert_user(&mut conn, "stop-role-editor");
        let viewer = insert_user(&mut conn, "stop-role-viewer");
        let session = insert_session(&mut conn, owner.id, "stop-roles");
        for (user_id, role) in [(editor.id, "editor"), (viewer.id, "viewer")] {
            diesel::insert_into(session_members::table)
                .values(NewSessionMember {
                    session_id: session.id,
                    user_id,
                    role: role.into(),
                })
                .execute(&mut conn)
                .unwrap();
        }
        let state = Arc::new(test_app_state(pool.clone()));
        let stop = |user| {
            crate::handlers::sessions::stop_session(
                State(state.clone()),
                CurrentUserId(user),
                Path(session.id),
                HeaderMap::new(),
            )
        };
        let register = || {
            let (sender, receiver) = crate::handlers::websocket::conn_channel(8);
            state.session_manager.register_session(
                session.id.into(),
                sender,
                CancellationToken::new(),
            );
            receiver
        };
        let paused = |conn: &mut PgConnection| {
            sessions::table
                .find(session.id)
                .select(sessions::paused)
                .first::<bool>(conn)
                .unwrap()
        };

        let mut editor_proxy = register();
        assert!(matches!(stop(viewer.id).await, Err(AppError::NotFound(_))));
        assert!(!paused(&mut conn));
        assert!(editor_proxy.try_recv().is_err());
        assert_eq!(
            stop(editor.id).await.unwrap().into_response().status(),
            StatusCode::ACCEPTED
        );
        assert!(paused(&mut conn));
        assert!(matches!(
            editor_proxy.try_recv().unwrap(),
            shared::ServerToProxy::SessionTerminated { .. }
        ));

        diesel::update(sessions::table.find(session.id))
            .set(sessions::paused.eq(false))
            .execute(&mut conn)
            .unwrap();
        let mut owner_proxy = register();
        assert_eq!(
            stop(owner.id).await.unwrap().into_response().status(),
            StatusCode::ACCEPTED
        );
        assert!(paused(&mut conn));
        assert!(matches!(
            owner_proxy.try_recv().unwrap(),
            shared::ServerToProxy::SessionTerminated { .. }
        ));

        diesel::delete(sessions::table.find(session.id))
            .execute(&mut conn)
            .unwrap();
        diesel::delete(users::table.filter(users::id.eq_any([owner.id, editor.id, viewer.id])))
            .execute(&mut conn)
            .unwrap();
    }

    #[tokio::test]
    async fn failed_persistence_leaves_proxy_running_then_success_stops_it() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let user = insert_user(&mut conn, "stop-order");
        let session = insert_session(&mut conn, user.id, "stop-order");
        let manager = SessionManager::new();
        let (sender, mut receiver) = crate::handlers::websocket::conn_channel(8);
        manager.register_session(session.id.into(), sender, CancellationToken::new());

        // PostgreSQL rejects the UPDATE in an aborted transaction. No live
        // stop may escape when persistence fails.
        diesel::sql_query("BEGIN").execute(&mut conn).unwrap();
        assert!(diesel::sql_query("SELECT 1 / 0")
            .execute(&mut conn)
            .is_err());
        assert!(persist_and_stop(&mut conn, &manager, &session).is_err());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), receiver.recv())
                .await
                .is_err()
        );
        diesel::sql_query("ROLLBACK").execute(&mut conn).unwrap();

        persist_and_stop(&mut conn, &manager, &session).unwrap();
        let paused: bool = crate::schema::sessions::table
            .find(session.id)
            .select(crate::schema::sessions::paused)
            .first(&mut conn)
            .unwrap();
        assert!(paused);
        assert!(matches!(
            receiver.recv().await,
            Some(shared::ServerToProxy::SessionTerminated { .. })
        ));
        // No launcher is connected; repeated stops still succeed.
        persist_and_stop(&mut conn, &manager, &session).unwrap();
    }

    #[tokio::test]
    async fn set_model_saves_launch_model_and_restarts_without_pausing() {
        use crate::{
            auth::CurrentUserId,
            errors::AppError,
            models::NewSessionMember,
            schema::{session_members, sessions},
            test_support::test_app_state,
        };
        use axum::{
            extract::{Path, State},
            http::HeaderMap,
            Json,
        };
        use std::sync::Arc;

        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "model-owner");
        let viewer = insert_user(&mut conn, "model-viewer");
        let session = insert_session(&mut conn, owner.id, "model-switch");
        diesel::insert_into(session_members::table)
            .values(NewSessionMember {
                session_id: session.id,
                user_id: viewer.id,
                role: "viewer".into(),
            })
            .execute(&mut conn)
            .unwrap();
        diesel::update(sessions::table.find(session.id))
            .set(sessions::claude_args.eq(crate::models::JsonVec(vec![
                "--verbose".to_string(),
                "--model".to_string(),
                "claude-opus-5-5".to_string(),
            ])))
            .execute(&mut conn)
            .unwrap();
        let state = Arc::new(test_app_state(pool.clone()));
        let set = |user, model: &str| {
            crate::handlers::sessions::set_session_model(
                State(state.clone()),
                CurrentUserId(user),
                Path(session.id),
                HeaderMap::new(),
                Json(shared::api::SetSessionModelRequest {
                    model: model.to_string(),
                }),
            )
        };
        let stored = |conn: &mut PgConnection| {
            sessions::table
                .find(session.id)
                .select((sessions::claude_args, sessions::paused))
                .first::<(crate::models::JsonVec<String>, bool)>(conn)
                .map(|(args, paused)| (args.0, paused))
                .unwrap()
        };
        let (sender, mut proxy) = crate::handlers::websocket::conn_channel(8);
        state
            .session_manager
            .register_session(session.id.into(), sender, CancellationToken::new());

        assert!(matches!(
            set(viewer.id, "claude-opus-5-6").await,
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            set(owner.id, "--dangerously-skip-permissions").await,
            Err(AppError::BadRequest(_))
        ));
        assert_eq!(stored(&mut conn).0[2], "claude-opus-5-5");
        assert!(proxy.try_recv().is_err());

        let done = set(owner.id, "claude-opus-5-6").await.unwrap();
        assert_eq!(done.0.model, "claude-opus-5-6");
        let (args, paused) = stored(&mut conn);
        assert_eq!(args, ["--verbose", "--model", "claude-opus-5-6"]);
        // Still wanted running, so reconciliation relaunches it on the new model.
        assert!(!paused);
        assert!(matches!(
            proxy.try_recv().unwrap(),
            shared::ServerToProxy::SessionTerminated { .. }
        ));
    }
}
