use super::{SessionId, SessionManager, WebClientSender};
use crate::db::DbPool;
use diesel::prelude::*;
use shared::{ServerToClient, ServerToProxy};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Permission request fields forwarded from a proxy.
pub struct PermissionRequestPayload {
    pub request_id: String,
    pub tool_name: String,
    pub input: serde_json::Value,
    pub permission_suggestions: Vec<shared::PermissionSuggestion>,
}

/// Store a permission request in the database and forward it to web clients.
pub fn handle_permission_request(
    session_manager: &SessionManager,
    key: &SessionId,
    session_id: Uuid,
    socket: u64,
    db_pool: &DbPool,
    notifications: &crate::push::NotificationSender,
    request: PermissionRequestPayload,
) {
    let PermissionRequestPayload {
        request_id,
        tool_name,
        input,
        permission_suggestions,
    } = request;
    use crate::schema::pending_permission_requests as pending;
    let Ok(mut conn) = db_pool.get() else {
        error!(
            "{}: session {session_id}: database unavailable",
            crate::markers::PERMISSION_REQUEST_PERSIST_FAILED
        );
        return;
    };
    let checkpoint = Uuid::new_v4();
    // Same rule the browser uses to pick a managed response, so the pending
    // row and the answer it receives can never disagree.
    let managed = shared::requires_fresh_human_decision(&input);
    let snippet = permission_input_snippet(&input);
    let push_tool = tool_name.clone();
    let published = session_manager.with_permission_proxy(key, Some(socket), |proxy| {
        let suggestions = (!permission_suggestions.is_empty())
            .then(|| crate::db::jsonb::JsonVec(permission_suggestions.clone()));
        let row = crate::models::NewPendingPermissionRequest {
            session_id,
            request_id: request_id.clone(),
            tool_name: tool_name.clone(),
            input: input.clone(),
            permission_suggestions: suggestions.clone(),
        };
        diesel::insert_into(pending::table)
            .values((
                &row,
                pending::id.eq(checkpoint),
                pending::proxy_generation.eq(proxy.permission_generation),
                pending::fresh_human_required.eq(managed),
            ))
            .on_conflict(pending::session_id)
            .do_update()
            .set((
                pending::id.eq(checkpoint),
                pending::request_id.eq(request_id),
                pending::tool_name.eq(&tool_name),
                pending::input.eq(&input),
                pending::permission_suggestions.eq(suggestions),
                pending::created_at.eq(diesel::dsl::now),
                pending::proxy_generation.eq(proxy.permission_generation),
                pending::fresh_human_required.eq(managed),
            ))
            .execute(&mut conn)?;
        session_manager.broadcast_to_web_clients(
            key,
            ServerToClient::PermissionRequest {
                request_id: checkpoint.to_string(),
                tool_name,
                input,
                permission_suggestions,
            },
        );
        Ok::<_, diesel::result::Error>(())
    });
    match published {
        Some(Ok(())) => notifications.emit(crate::push::NotificationEvent::PermissionRequest {
            session_id,
            session_name: String::new(),
            tool_name: push_tool,
            input_snippet: snippet,
        }),
        Some(Err(e)) => error!(
            "{}: session {session_id}: {e}",
            crate::markers::PERMISSION_REQUEST_PERSIST_FAILED
        ),
        None => (),
    }
}

/// A delayed withdrawal must not erase another socket's checkpoint even when
/// a restarted native app-server reused the same numeric JSON-RPC request id.
pub fn handle_permission_cancelled(
    manager: &SessionManager,
    key: &SessionId,
    session_id: Uuid,
    socket: u64,
    pool: &DbPool,
    request_id: String,
) {
    use crate::schema::pending_permission_requests as pending;
    let result = (|| -> Result<(), crate::errors::AppError> {
        let mut conn = pool.get()?;
        manager
            .with_permission_proxy(key, Some(socket), |proxy| {
                let removed = diesel::delete(
                    pending::table
                        .filter(pending::session_id.eq(session_id))
                        .filter(pending::request_id.eq(request_id))
                        .filter(pending::proxy_generation.eq(proxy.permission_generation)),
                )
                .returning(pending::id)
                .get_result::<Uuid>(&mut conn)
                .optional()?;
                if let Some(id) = removed {
                    manager.broadcast_to_web_clients(
                        key,
                        ServerToClient::PermissionCancelled {
                            request_id: id.to_string(),
                        },
                    );
                }
                Ok::<_, diesel::result::Error>(())
            })
            .transpose()?;
        Ok(())
    })();
    if let Err(e) = result {
        error!(
            "{}: session {session_id}: {e:?}",
            crate::markers::PERMISSION_CANCEL_PERSIST_FAILED
        );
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

pub(super) enum BrowserDecision {
    Ordinary(shared::PermissionResponseFields),
    Human {
        checkpoint: String,
        decision: shared::HumanDecision,
    },
}

/// The browser knows only the single-use row UUID. Consume it and commit the
/// audit receipt before addressing the live connection that issued it. No
/// response enters the offline replay queue.
pub(super) fn handle_permission_response(
    manager: &SessionManager,
    key: &SessionId,
    session_id: Uuid,
    pool: &DbPool,
    actor: Uuid,
    answer: BrowserDecision,
) -> Result<bool, crate::errors::AppError> {
    use crate::schema::{
        managed_permission_decisions as audit, pending_permission_requests as pending,
    };
    let (checkpoint, human) = match &answer {
        BrowserDecision::Ordinary(fields) => (&fields.request_id, None),
        BrowserDecision::Human {
            checkpoint,
            decision,
        } => (checkpoint, Some(*decision)),
    };
    let Ok(checkpoint) = Uuid::parse_str(checkpoint) else {
        return Ok(false);
    };
    let mut conn = pool.get()?;
    manager
        .with_permission_proxy(key, None, |proxy| {
            let request = conn.transaction::<_, diesel::result::Error, _>(|conn| {
                if human.is_some()
                    && !crate::handlers::session_access::lock_checkpoint_mutator(
                        conn, session_id, actor,
                    )?
                {
                    return Ok(None);
                }
                let native = diesel::delete(
                    pending::table
                        .find(checkpoint)
                        .filter(pending::session_id.eq(session_id))
                        .filter(pending::proxy_generation.eq(proxy.permission_generation))
                        .filter(pending::fresh_human_required.eq(human.is_some())),
                )
                .returning(pending::request_id)
                .get_result::<String>(conn)
                .optional()?;
                if let (Some(request), Some(decision)) = (&native, human) {
                    diesel::insert_into(audit::table)
                        .values((
                            audit::checkpoint_id.eq(checkpoint),
                            audit::session_id.eq(session_id),
                            audit::request_id.eq(request),
                            audit::proxy_generation.eq(proxy.permission_generation),
                            audit::actor_id.eq(actor),
                            audit::decision.eq(decision.as_str()),
                        ))
                        .execute(conn)?;
                }
                Ok(native)
            })?;
            let Some(request_id) = request else {
                return Ok(false);
            };
            let response = match answer {
                BrowserDecision::Ordinary(mut fields) => {
                    fields.request_id = request_id;
                    ServerToProxy::PermissionResponse(fields)
                }
                BrowserDecision::Human { decision, .. } => {
                    ServerToProxy::ManagedPermissionResponse {
                        request_id,
                        decision,
                    }
                }
            };
            manager.broadcast_to_web_clients(
                key,
                ServerToClient::PermissionCancelled {
                    request_id: checkpoint.to_string(),
                },
            );
            Ok(proxy.sender.send(response).is_ok())
        })
        .unwrap_or(Ok(false))
}

/// Clear obsolete prompts from the dashboard when a new socket registers.
pub(super) fn retire_superseded_permissions(
    manager: &SessionManager,
    key: &SessionId,
    session: Uuid,
    socket: u64,
    pool: &DbPool,
) {
    use crate::schema::pending_permission_requests as pending;
    let result = (|| -> Result<(), crate::errors::AppError> {
        let mut conn = pool.get()?;
        manager
            .with_permission_proxy(key, Some(socket), |proxy| {
                let removed = diesel::delete(
                    pending::table
                        .filter(pending::session_id.eq(session))
                        .filter(
                            pending::proxy_generation
                                .is_null()
                                .or(pending::proxy_generation.ne(proxy.permission_generation)),
                        ),
                )
                .returning((pending::id, pending::request_id, pending::proxy_generation))
                .get_result::<(Uuid, String, Option<Uuid>)>(&mut conn)
                .optional()?;
                if let Some((id, request, generation)) = removed {
                    manager.broadcast_to_web_clients(
                        key,
                        ServerToClient::PermissionCancelled {
                            request_id: if generation.is_some() {
                                id.to_string()
                            } else {
                                request
                            },
                        },
                    );
                }
                Ok::<_, diesel::result::Error>(())
            })
            .transpose()?;
        Ok(())
    })();
    if let Err(e) = result {
        error!(
            "{}: session {session}: {e:?}",
            crate::markers::PERMISSION_CANCEL_PERSIST_FAILED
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
    .returning((pending::id, pending::request_id, pending::proxy_generation))
    .get_result::<(Uuid, String, Option<Uuid>)>(conn)
    .optional()
    .map(|row| {
        row.map(|(id, request, generation)| {
            if generation.is_some() {
                id.to_string()
            } else {
                request
            }
        })
    })
}

/// Replay a pending permission request from the database to a newly connected web client.
pub fn replay_pending_permission(
    manager: &SessionManager,
    key: &SessionId,
    db_pool: &DbPool,
    session_id: Uuid,
    tx: &WebClientSender,
) {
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
    manager.with_permission_proxy(key, None, |proxy| {
        if let Ok(pending) = pending_permission_requests::table
            .filter(pending_permission_requests::proxy_generation.eq(proxy.permission_generation))
            .filter(pending_permission_requests::session_id.eq(session_id))
            .first::<crate::models::PendingPermissionRequest>(&mut conn)
        {
            info!(
                "Replaying pending permission request for session {}: {} ({})",
                session_id, pending.tool_name, pending.request_id
            );

            let suggestions: Vec<shared::PermissionSuggestion> = pending
                .permission_suggestions
                .map(|suggestions| suggestions.0)
                .unwrap_or_default();

            let _ = tx.send(ServerToClient::PermissionRequest {
                request_id: pending.id.to_string(),
                tool_name: pending.tool_name,
                input: pending.input,
                permission_suggestions: suggestions,
            });
        }
    });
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
    fn managed_checkpoint_is_bound_to_a_live_socket_and_consumed_once() {
        use super::super::session_manager::conn_channel;
        use crate::schema::{
            managed_permission_decisions as audit, pending_permission_requests as pending,
        };
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let actor = insert_user(&mut conn, "managed-checkpoint");
        let session = insert_session(&mut conn, actor.id, "human-command");
        let key = SessionId::from(session.id);
        let manager = SessionManager::new();
        let notifications = crate::push::channel().0;
        let issue = |socket| {
            handle_permission_request(
                &manager,
                &key,
                session.id,
                socket,
                &pool,
                &notifications,
                PermissionRequestPayload {
                    request_id: "same-native-id".into(),
                    tool_name: "Bash".into(),
                    input: serde_json::json!({"kind":"humanCommand"}),
                    permission_suggestions: vec![],
                },
            );
            pending::table
                .filter(pending::session_id.eq(session.id))
                .select(pending::id)
                .first::<Uuid>(&mut pool.get().unwrap())
                .unwrap()
        };
        let decide = |id: Uuid| {
            handle_permission_response(
                &manager,
                &key,
                session.id,
                &pool,
                actor.id,
                BrowserDecision::Human {
                    checkpoint: id.to_string(),
                    decision: shared::HumanDecision::Allow,
                },
            )
            .unwrap()
        };
        let register = || {
            let (tx, rx) = conn_channel(8);
            (
                manager.register_session(key, tx, tokio_util::sync::CancellationToken::new()),
                rx,
            )
        };
        let (first, _old_rx) = register();
        let original = issue(first);
        let (second, mut live_rx) = register();
        assert!(!decide(original));
        let current = issue(second);
        assert_ne!(original, current);
        use crate::schema::users;
        diesel::update(users::table.find(actor.id))
            .set(users::disabled.eq(true))
            .execute(&mut conn)
            .unwrap();
        assert!(!decide(current));
        diesel::update(users::table.find(actor.id))
            .set(users::disabled.eq(false))
            .execute(&mut conn)
            .unwrap();
        let revoked = insert_user(&mut conn, "revoked-checkpoint-actor");
        assert!(!handle_permission_response(
            &manager,
            &key,
            session.id,
            &pool,
            revoked.id,
            BrowserDecision::Human {
                checkpoint: current.to_string(),
                decision: shared::HumanDecision::Allow
            }
        )
        .unwrap());
        assert!(!decide(original));
        handle_permission_cancelled(
            &manager,
            &key,
            session.id,
            first,
            &pool,
            "same-native-id".into(),
        );
        assert!(!handle_permission_response(
            &manager,
            &key,
            session.id,
            &pool,
            actor.id,
            BrowserDecision::Ordinary(shared::PermissionResponseFields {
                request_id: current.to_string(),
                allow: true,
                input: None,
                permissions: vec![],
                reason: None
            })
        )
        .unwrap());
        let start = std::sync::Barrier::new(2);
        let winners = std::thread::scope(|scope| {
            let run = || {
                start.wait();
                decide(current)
            };
            let other = scope.spawn(|| {
                start.wait();
                decide(current)
            });
            let first = run();
            usize::from(first) + usize::from(other.join().unwrap())
        });
        assert_eq!(winners, 1);
        assert!(!decide(current));
        assert!(
            matches!(live_rx.try_recv().unwrap(), ServerToProxy::ManagedPermissionResponse {request_id,decision:shared::HumanDecision::Allow} if request_id=="same-native-id")
        );
        assert!(live_rx.try_recv().is_err());
        let receipt = audit::table
            .find(current)
            .select((
                audit::actor_id,
                audit::decision,
                audit::request_id,
                audit::decided_at,
            ))
            .first::<(Uuid, String, String, chrono::DateTime<chrono::Utc>)>(&mut conn)
            .unwrap();
        assert_eq!(receipt.0, actor.id);
        assert_eq!(receipt.1, "allow");
        assert_eq!(receipt.2, "same-native-id");
        assert!(receipt.3 <= chrono::Utc::now());
    }

    #[test]
    fn cancellation_clears_only_matching_session_and_request_from_replay() {
        use crate::schema::pending_permission_requests;
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "permission-cancel");
        let session = insert_session(&mut conn, owner.id, "cancelled");
        let other = insert_session(&mut conn, owner.id, "unaffected");
        let manager = SessionManager::new();
        let mut fixtures = Vec::new();
        for session_id in [session.id, other.id] {
            let key = SessionId::from(session_id);
            let (proxy, _rx) = super::super::session_manager::conn_channel(16);
            let socket =
                manager.register_session(key, proxy, tokio_util::sync::CancellationToken::new());
            let generation = manager
                .with_permission_proxy(&key, Some(socket), |p| p.permission_generation)
                .unwrap();
            let checkpoint = diesel::insert_into(pending_permission_requests::table)
                .values((
                    crate::models::NewPendingPermissionRequest {
                        session_id,
                        request_id: "current".into(),
                        tool_name: "Bash".into(),
                        input: serde_json::Value::Null,
                        permission_suggestions: None,
                    },
                    pending_permission_requests::proxy_generation.eq(generation),
                ))
                .returning(pending_permission_requests::id)
                .get_result::<Uuid>(&mut conn)
                .unwrap();
            fixtures.push((key, socket, checkpoint.to_string()));
        }
        let (key, socket, checkpoint) = &fixtures[0];
        let (tx, mut rx) = super::super::session_manager::conn_channel(16);
        manager.add_web_client(*key, tx.clone());
        handle_permission_cancelled(&manager, key, session.id, *socket, &pool, "older".into());
        assert!(rx.try_recv().is_err());
        replay_pending_permission(&manager, key, &pool, session.id, &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::PermissionRequest {request_id,..} if &request_id==checkpoint)
        );
        handle_permission_cancelled(&manager, key, session.id, *socket, &pool, "current".into());
        assert!(
            matches!(rx.try_recv().unwrap(), ServerToClient::PermissionCancelled {request_id} if &request_id==checkpoint)
        );
        replay_pending_permission(&manager, key, &pool, session.id, &tx);
        assert!(rx.try_recv().is_err());
        replay_pending_permission(&manager, &fixtures[1].0, &pool, other.id, &tx);
        assert!(
            matches!(rx.try_recv().unwrap(),ServerToClient::PermissionRequest {request_id,..} if request_id==fixtures[1].2)
        );
    }
}
