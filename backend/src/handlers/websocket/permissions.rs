use super::{SessionId, SessionManager, WebClientSender};
use crate::db::DbPool;
use diesel::prelude::*;
use shared::{ServerToClient, ServerToProxy};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Store a permission request in the database and forward it to web clients.
#[allow(clippy::too_many_arguments)]
pub fn handle_permission_request(
    session_manager: &SessionManager,
    session_key: &Option<SessionId>,
    db_session_id: Option<Uuid>,
    db_pool: &DbPool,
    notifications: &crate::push::NotificationSender,
    request_id: String,
    tool_name: String,
    input: serde_json::Value,
    permission_suggestions: Vec<shared::PermissionSuggestion>,
) {
    // Store in database for replay on reconnect
    if let Some(session_id) = db_session_id {
        match db_pool.get() {
            Ok(mut conn) => {
                use crate::schema::pending_permission_requests;

                let suggestions_json = if permission_suggestions.is_empty() {
                    None
                } else {
                    Some(serde_json::to_value(&permission_suggestions).unwrap_or_default())
                };

                let new_request = crate::models::NewPendingPermissionRequest {
                    session_id,
                    request_id: request_id.clone(),
                    tool_name: tool_name.clone(),
                    input: input.clone(),
                    permission_suggestions: suggestions_json.clone(),
                };

                if let Err(e) = diesel::insert_into(pending_permission_requests::table)
                    .values(&new_request)
                    .on_conflict(pending_permission_requests::session_id)
                    .do_update()
                    .set((
                        pending_permission_requests::request_id.eq(&request_id),
                        pending_permission_requests::tool_name.eq(&tool_name),
                        pending_permission_requests::input.eq(&input),
                        pending_permission_requests::permission_suggestions.eq(suggestions_json),
                        pending_permission_requests::created_at.eq(diesel::dsl::now),
                    ))
                    .execute(&mut conn)
                {
                    error!("Failed to store pending permission request: {}", e);
                }
            }
            Err(e) => {
                error!(
                    "Failed to get database connection for storing permission request: {}",
                    e
                );
            }
        }
    }

    // Keep the tool name and a compact input excerpt for the push event
    // before the fanout moves them. The excerpt is only shown to users who
    // opted into `content_detail = snippet` (O4a); the dispatcher hard-caps
    // it again at payload build.
    let push_tool_name = tool_name.clone();
    let push_input_snippet = permission_input_snippet(&input);

    // Forward to web clients
    if let Some(ref key) = session_key {
        info!(
            "Permission request from proxy for tool: {} (request_id: {}, suggestions: {})",
            tool_name,
            request_id,
            permission_suggestions.len()
        );
        session_manager.broadcast_to_web_clients(
            key,
            ServerToClient::PermissionRequest {
                request_id,
                tool_name,
                input,
                permission_suggestions,
            },
        );
    }

    // Emit a push notification (mobile-apps plan §8.1 — the highest-value
    // interrupt). The dispatcher resolves the owning user and suppresses the
    // push only while that conversation is actively being viewed.
    // `session_name` is left empty; the dispatcher backfills it from the row.
    if let Some(session_id) = db_session_id {
        notifications.emit(crate::push::NotificationEvent::PermissionRequest {
            session_id,
            session_name: String::new(),
            tool_name: push_tool_name,
            input_snippet: push_input_snippet,
        });
    }
}

/// Withdraw only the named request so a delayed cancel cannot erase a newer
/// prompt. Delete its replay row as well as dismissing the live dialog; this
/// control frame is never persisted in the transcript and receives no reply.
pub fn handle_permission_cancelled(
    session_manager: &SessionManager,
    session_key: &Option<SessionId>,
    db_session_id: Option<Uuid>,
    db_pool: &DbPool,
    request_id: String,
) {
    if let Some(session_id) = db_session_id {
        let result = db_pool
            .get()
            .map_err(|e| e.to_string())
            .and_then(|mut conn| {
                use crate::schema::pending_permission_requests;
                diesel::delete(
                    pending_permission_requests::table
                        .filter(pending_permission_requests::session_id.eq(session_id))
                        .filter(pending_permission_requests::request_id.eq(&request_id)),
                )
                .execute(&mut conn)
                .map_err(|e| e.to_string())
            });
        if let Err(e) = result {
            error!(
                "{}: session {} request {}: {}",
                crate::markers::PERMISSION_CANCEL_PERSIST_FAILED,
                session_id,
                request_id,
                e
            );
        }
    }
    if let Some(key) = session_key {
        session_manager
            .broadcast_to_web_clients(key, ServerToClient::PermissionCancelled { request_id });
    }
}

/// Compact one-line excerpt of a permission request's tool input for the
/// snippet content level. Prefers the human-meaningful field the common tools
/// put front and center (`command`, `file_path`, `url`); otherwise falls back
/// to the compact JSON. Length is only roughly bounded here — the dispatcher
/// enforces the hard cap when it builds the payload body.
fn permission_input_snippet(input: &serde_json::Value) -> Option<String> {
    const ROUGH_MAX: usize = 200;
    let primary = ["command", "file_path", "url"]
        .iter()
        .find_map(|k| input.get(k).and_then(|v| v.as_str()))
        .map(str::to_string)
        .or_else(|| serde_json::to_string(input).ok())?;
    let one_line = shared::strings::collapse_whitespace(&primary);
    if one_line.is_empty() {
        return None;
    }
    Some(one_line.chars().take(ROUGH_MAX).collect())
}

/// Handle a permission response from a web client: clear from DB and forward to proxy.
#[allow(clippy::too_many_arguments)]
pub fn handle_permission_response(
    session_manager: &SessionManager,
    session_key: &SessionId,
    session_id: Uuid,
    db_pool: &DbPool,
    request_id: String,
    allow: bool,
    input: Option<serde_json::Value>,
    permissions: Vec<shared::PermissionSuggestion>,
    reason: Option<String>,
) {
    info!(
        "Web client sending PermissionResponse: {} -> {} (permissions: {}, reason: {:?})",
        request_id,
        if allow { "allow" } else { "deny" },
        permissions.len(),
        reason
    );

    // Clear pending permission request from database
    match db_pool.get() {
        Ok(mut conn) => {
            use crate::schema::pending_permission_requests;
            if let Err(e) = diesel::delete(
                pending_permission_requests::table
                    .filter(pending_permission_requests::session_id.eq(session_id)),
            )
            .execute(&mut conn)
            {
                error!("Failed to clear pending permission request: {}", e);
            }
        }
        Err(e) => {
            error!(
                "Failed to get database connection for clearing permission request: {}",
                e
            );
        }
    }

    if !session_manager.send_to_session(
        session_key,
        ServerToProxy::PermissionResponse(shared::PermissionResponseFields {
            request_id,
            allow,
            input,
            permissions,
            reason,
        }),
    ) {
        warn!(
            "Failed to send PermissionResponse to session '{}', session not connected",
            session_key
        );
    }
}

/// A scheduled resume uses a new unbound launch token. Its native process
/// cannot answer a permission request from the process that was stopped.
/// A reconnect uses the same bound token and keeps its live request.
pub(super) fn remove_permissions_before_scheduled_launch(
    conn: &mut diesel::PgConnection,
    session: Uuid,
    token: &str,
) -> QueryResult<Option<String>> {
    use crate::schema::{pending_permission_requests as pending, proxy_auth_tokens as tokens};

    let newer_launch = diesel::dsl::exists(
        tokens::table
            .filter(tokens::token_hash.eq(crate::jwt::hash_token(token)))
            .filter(tokens::name.eq(crate::handlers::proxy_tokens::LAUNCH_TOKEN_NAME))
            .filter(tokens::session_id.is_null())
            .filter(tokens::created_at.gt(pending::created_at)),
    );
    diesel::delete(
        pending::table
            .filter(pending::session_id.eq(session))
            .filter(newer_launch),
    )
    .returning(pending::request_id)
    .get_result(conn)
    .optional()
}

/// Replay a pending permission request from the database to a newly connected web client.
pub fn replay_pending_permission(db_pool: &DbPool, session_id: Uuid, tx: &WebClientSender) {
    let mut conn = match db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            warn!(
                "Failed to get database connection for replaying permission request: {}",
                e
            );
            return;
        }
    };

    use crate::schema::pending_permission_requests;
    if let Ok(pending) = pending_permission_requests::table
        .filter(pending_permission_requests::session_id.eq(session_id))
        .first::<crate::models::PendingPermissionRequest>(&mut conn)
    {
        info!(
            "Replaying pending permission request for session {}: {} ({})",
            session_id, pending.tool_name, pending.request_id
        );

        let suggestions: Vec<shared::PermissionSuggestion> = pending
            .permission_suggestions
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let _ = tx.send(ServerToClient::PermissionRequest {
            request_id: pending.request_id,
            tool_name: pending.tool_name,
            input: pending.input,
            permission_suggestions: suggestions,
        });
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;
    use crate::test_support::{insert_session, insert_user, shared_pool};

    #[test]
    fn fresh_scheduled_resume_removes_only_the_previous_process_approval() {
        use crate::handlers::proxy_tokens::{
            issue_proxy_token, link_token_to_session, TokenPersist, LAUNCH_TOKEN_NAME,
        };
        use crate::schema::pending_permission_requests as pending;

        let Some(pool) = shared_pool() else { return };
        let state = crate::test_support::test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let user = insert_user(&mut conn, "scheduled-approval");
        let session = insert_session(&mut conn, user.id, "scheduled reuse");
        let other = insert_session(&mut conn, user.id, "concurrent session");
        let token = |conn: &mut diesel::PgConnection| {
            issue_proxy_token(
                conn,
                state.jwt_secret.as_bytes(),
                user.id,
                TokenPersist::Create {
                    name: LAUNCH_TOKEN_NAME,
                },
                None,
            )
            .unwrap()
            .token
        };
        let original = token(&mut conn);
        link_token_to_session(&mut conn, &original, session.id);
        let put_pending = |conn: &mut diesel::PgConnection, session_id: Uuid, request_id: &str| {
            diesel::insert_into(pending::table)
                .values(crate::models::NewPendingPermissionRequest {
                    session_id,
                    request_id: request_id.into(),
                    tool_name: "Bash".into(),
                    input: serde_json::Value::Null,
                    permission_suggestions: None,
                })
                .execute(conn)
                .unwrap();
        };
        put_pending(&mut conn, session.id, "before-timeout");
        put_pending(&mut conn, other.id, "unrelated-live-request");
        diesel::update(pending::table.filter(pending::session_id.eq(session.id)))
            .set(
                pending::created_at
                    .eq(chrono::Utc::now().naive_utc() - chrono::Duration::minutes(1)),
            )
            .execute(&mut conn)
            .unwrap();

        // Reconnecting the existing process must still replay its request.
        assert_eq!(
            remove_permissions_before_scheduled_launch(&mut conn, session.id, &original).unwrap(),
            None
        );
        // The process was stopped without sending a cancel. A fresh launch
        // resumes the same Portal session using a new launcher token.
        let resumed = token(&mut conn);
        assert_eq!(
            remove_permissions_before_scheduled_launch(&mut conn, session.id, &resumed)
                .unwrap()
                .as_deref(),
            Some("before-timeout")
        );
        assert_eq!(
            pending::table
                .filter(pending::session_id.eq(other.id))
                .select(pending::request_id)
                .first::<String>(&mut conn)
                .unwrap(),
            "unrelated-live-request"
        );

        put_pending(&mut conn, session.id, "new-live-request");
        diesel::update(pending::table.filter(pending::session_id.eq(session.id)))
            .set(
                pending::created_at
                    .eq(chrono::Utc::now().naive_utc() + chrono::Duration::minutes(1)),
            )
            .execute(&mut conn)
            .unwrap();
        // A second registration racing with a newer request cannot delete it,
        // even before the new launch token is bound.
        assert_eq!(
            remove_permissions_before_scheduled_launch(&mut conn, session.id, &resumed).unwrap(),
            None
        );
        link_token_to_session(&mut conn, &resumed, session.id);
        assert_eq!(
            remove_permissions_before_scheduled_launch(&mut conn, session.id, &resumed).unwrap(),
            None
        );
        assert_eq!(
            pending::table
                .filter(pending::session_id.eq(session.id))
                .select(pending::request_id)
                .first::<String>(&mut conn)
                .unwrap(),
            "new-live-request"
        );
    }

    #[test]
    fn cancellation_clears_only_matching_session_and_request_from_replay() {
        use crate::schema::pending_permission_requests;
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "permission-cancel");
        let session = insert_session(&mut conn, owner.id, "cancelled");
        let other = insert_session(&mut conn, owner.id, "unaffected");
        for session_id in [session.id, other.id] {
            diesel::insert_into(pending_permission_requests::table)
                .values(crate::models::NewPendingPermissionRequest {
                    session_id,
                    request_id: "current".into(),
                    tool_name: "Bash".into(),
                    input: serde_json::Value::Null,
                    permission_suggestions: None,
                })
                .execute(&mut conn)
                .unwrap();
        }
        let manager = SessionManager::new();
        let key = SessionId::new(session.id.to_string());
        let (tx, mut rx) = super::super::session_manager::conn_channel(16);
        manager.add_web_client(key.clone(), tx.clone());
        handle_permission_cancelled(
            &manager,
            &Some(key.clone()),
            Some(session.id),
            &pool,
            "older".into(),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::PermissionCancelled { request_id } if request_id == "older")
        );
        replay_pending_permission(&pool, session.id, &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::PermissionRequest { request_id, .. } if request_id == "current")
        );

        handle_permission_cancelled(
            &manager,
            &Some(key),
            Some(session.id),
            &pool,
            "current".into(),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::PermissionCancelled { request_id } if request_id == "current")
        );
        replay_pending_permission(&pool, session.id, &tx);
        assert!(rx.try_recv().is_err(), "withdrawn prompts must not replay");
        replay_pending_permission(&pool, other.id, &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::PermissionRequest { request_id, .. } if request_id == "current")
        );
    }
}
