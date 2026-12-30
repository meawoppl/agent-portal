use axum::{
    extract::{Path, State},
    Json,
};
use diesel::prelude::*;
use serde::Serialize;
use shared::api::{
    AddMemberRequest, ResolveProxySessionRequest, ResolveProxySessionResponse, SessionMemberInfo,
    SessionMembersResponse, UpdateMemberRoleRequest,
};
use shared::{SessionRole, SessionStatus};
use std::sync::Arc;
use uuid::Uuid;

use crate::{
    auth::CurrentUserId,
    errors::AppError,
    handlers::responses::EmptyResponse,
    models::{Message, NewSessionMember, Session, SessionMember},
    AppState,
};

/// Session with the current user's role included.
///
/// Serializes via `#[serde(flatten)]` of the full `Session` row plus a
/// typed `my_role` — this is the on-wire shape consumed by the frontend.
/// The frontend deserializes the same bytes into `shared::api::SessionsResponse`
/// (whose `sessions` field is `Vec<shared::SessionInfo>`); `SessionInfo`
/// silently drops the per-row stats fields it doesn't care about
/// (`total_cost_usd`, `input_tokens`, `input_seq`, etc.). Don't shrink this
/// struct without also auditing every other consumer of the wire shape.
#[derive(Debug, Serialize)]
pub struct SessionWithRole {
    #[serde(flatten)]
    pub session: Session,
    pub my_role: SessionRole,
}

#[derive(Debug, Serialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionWithRole>,
}

fn redact_session_metadata(session: &mut Session, rules: &crate::secrets::redaction::Redactor) {
    session.session_name = rules.redact_str(&session.session_name);
    session.working_directory = rules.redact_str(&session.working_directory);
    session.hostname = rules.redact_str(&session.hostname);
    for text in [
        &mut session.git_branch,
        &mut session.pr_url,
        &mut session.repo_url,
    ]
    .into_iter()
    .flatten()
    {
        *text = rules.redact_str(text);
    }
    for arg in &mut session.claude_args.0 {
        *arg = rules.redact_str(arg);
    }
    for pr in &mut session.open_prs.0 {
        pr.url = rules.redact_str(&pr.url);
        pr.branch = rules.redact_str(&pr.branch);
    }
}

pub async fn list_sessions(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
) -> Result<Json<SessionListResponse>, AppError> {
    let manager = app_state.session_manager.clone();
    app_state
        .with_db(move |conn| {
            use crate::schema::{session_members, sessions};

            let results: Vec<(Session, String)> = sessions::table
                .inner_join(session_members::table.on(session_members::session_id.eq(sessions::id)))
                .filter(session_members::user_id.eq(current_user_id))
                .filter(sessions::status.ne(SessionStatus::Replaced.as_str()))
                .select((Session::as_select(), session_members::role))
                .order((
                    sessions::last_messaged_at.desc(),
                    sessions::created_at.desc(),
                    sessions::id.asc(),
                ))
                .load(conn)?;

            let sessions_with_role = results
                .into_iter()
                .map(|(mut session, role)| {
                    // `Session::launcher_version` (the DB column added in #1454) holds
                    // the launcher version captured at session-create time. This wire
                    // shape has always exposed the *live* launcher version, so replace
                    // the flattened value with the currently-connected one. Carrying
                    // both a flattened and a separate explicit `launcher_version` field
                    // produced a duplicate JSON key that failed frontend deserialization
                    // (emptying the whole session list) whenever a launcher was online.
                    session.launcher_version = manager.launcher_version(session.launcher_id);
                    let rules =
                        crate::secrets::redaction::snapshot_for_user(conn, session.user_id)?;
                    redact_session_metadata(&mut session, &rules);
                    Ok::<_, AppError>(SessionWithRole {
                        session,
                        my_role: role.parse().unwrap_or(SessionRole::Unknown),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            Ok(Json(SessionListResponse {
                sessions: sessions_with_role,
            }))
        })
        .await
}

/// Change only the durable Portal display name; running agents keep their IDs
/// and processes. Registration intentionally preserves this database-owned name.
pub async fn rename_session(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    Json(request): Json<shared::api::RenameSessionRequest>,
) -> Result<Json<shared::api::RenameSessionResponse>, AppError> {
    use crate::schema::sessions;
    let mut conn = app_state.conn()?;
    let session =
        crate::handlers::session_access::verify_session_mutator(&mut conn, session_id, user_id)?;
    let name =
        shared::api::validate_session_name(&request.session_name).map_err(AppError::BadRequest)?;
    if session.session_name != name {
        let changed = diesel::update(sessions::table.find(session_id))
            .set((
                sessions::session_name.eq(name),
                // A metadata-only rename must reach the next archive, including
                // close-before-next-message. Leave activity/order timestamps alone.
                sessions::archived_at.eq(None::<chrono::NaiveDateTime>),
            ))
            .execute(&mut conn)?;
        if changed == 0 {
            return Err(AppError::NotFound("Session not found"));
        }
    }
    Ok(Json(shared::api::RenameSessionResponse {
        session_id,
        session_name: name.to_string(),
    }))
}

/// Save the model a session launches with and, if it is running, restart it
/// on that model. The conversation carries over: the restart is the same
/// relaunch heartbeat reconciliation gives any unpaused session that is not
/// running, and it resumes the session.
///
/// Editing the stored arguments alone is not enough while the process runs:
/// a reconnecting proxy re-registers with the arguments it was started with
/// (`session_lifecycle::reattach`), which would quietly restore the old model.
/// Restarting is what makes the change stick.
pub async fn set_session_model(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
    Json(request): Json<shared::api::SetSessionModelRequest>,
) -> Result<Json<shared::api::SetSessionModelResponse>, AppError> {
    use crate::schema::sessions;
    crate::auth::require_session_lifecycle_scope(&app_state, &headers, session_id)?;
    let mut conn = app_state.conn()?;
    let session =
        crate::handlers::session_access::verify_session_mutator(&mut conn, session_id, user_id)?;
    if session.status == SessionStatus::Replaced.as_str() {
        return Err(AppError::Conflict("Session has been replaced"));
    }
    let model = shared::model_args::validate_model_id(&request.model)
        .map_err(AppError::BadRequest)?
        .to_string();
    let agent_type = shared::AgentType::parse_or_default(&session.agent_type);
    let args = shared::model_args::with_model(agent_type, &session.claude_args.0, &model);

    let changed = diesel::update(sessions::table.find(session_id))
        .set(sessions::claude_args.eq(crate::models::JsonVec(args)))
        .execute(&mut conn)?;
    if changed == 0 {
        return Err(AppError::NotFound("Session not found"));
    }

    // Stop without pausing: the durable state still says "run", so the
    // launcher relaunches it with the arguments saved above. A paused session
    // simply starts on the new model when it is resumed.
    let restarting = !session.paused && {
        app_state.session_manager.disconnect_session(session_id);
        app_state
            .session_manager
            .stop_session_on_launcher(session_id, None, None)
    };

    Ok(Json(shared::api::SetSessionModelResponse {
        session_id,
        model,
        restarting,
    }))
}

pub async fn resolve_proxy_session(
    State(app_state): State<Arc<AppState>>,
    Json(req): Json<ResolveProxySessionRequest>,
) -> Result<Json<ResolveProxySessionResponse>, AppError> {
    let mut conn = app_state.conn()?;
    let current_user_id = proxy_request_user_id(&app_state, &mut conn, req.auth_token.as_deref())?;

    use crate::schema::{session_members, sessions};

    let mut query = sessions::table
        .inner_join(session_members::table.on(session_members::session_id.eq(sessions::id)))
        .filter(session_members::user_id.eq(current_user_id))
        .filter(sessions::working_directory.eq(req.working_directory))
        .filter(sessions::agent_type.eq(req.agent_type.as_str()))
        .filter(sessions::scheduled_task_id.is_null())
        .filter(sessions::status.ne(SessionStatus::Replaced.as_str()))
        .filter(sessions::paused.eq(false))
        .select(Session::as_select())
        .into_boxed();

    if let Some(hostname) = req
        .hostname
        .as_deref()
        .filter(|h| shared::strings::is_non_empty(h))
    {
        query = query.filter(sessions::hostname.eq(hostname));
    }

    let session = query
        .order((sessions::last_activity.desc(), sessions::created_at.desc()))
        .first::<Session>(&mut conn)
        .optional()?;

    Ok(Json(match session {
        Some(session) => ResolveProxySessionResponse {
            session_id: Some(session.id),
            session_name: Some(session.session_name),
            created_at: Some(session.created_at.and_utc().to_rfc3339()),
            last_activity: Some(session.last_activity.and_utc().to_rfc3339()),
        },
        None => ResolveProxySessionResponse {
            session_id: None,
            session_name: None,
            created_at: None,
            last_activity: None,
        },
    }))
}

fn proxy_request_user_id(
    app_state: &AppState,
    conn: &mut diesel::pg::PgConnection,
    auth_token: Option<&str>,
) -> Result<Uuid, AppError> {
    if let Some(token) = auth_token {
        return crate::handlers::proxy_tokens::verify_and_get_user(app_state, conn, token)
            .map(|(user_id, _)| user_id);
    }

    if app_state.dev_mode {
        return Ok(crate::auth::dev_user(conn)?.id);
    }

    Err(AppError::Unauthorized)
}

#[derive(Debug, Serialize)]
pub struct SessionDetailResponse {
    pub session: Session,
    pub recent_messages: Vec<Message>,
}

pub async fn get_session(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
) -> Result<Json<SessionDetailResponse>, AppError> {
    let mut conn = app_state.conn()?;

    use crate::schema::{messages, session_members, sessions};

    let mut session = sessions::table
        .inner_join(session_members::table.on(session_members::session_id.eq(sessions::id)))
        .filter(sessions::id.eq(session_id))
        .filter(session_members::user_id.eq(current_user_id))
        .select(Session::as_select())
        .first::<Session>(&mut conn)
        .optional()?
        .ok_or(AppError::NotFound("Session not found"))?;

    let mut recent_messages = messages::table
        .filter(messages::session_id.eq(session_id))
        .order(messages::created_at.desc())
        .limit(50)
        .load::<Message>(&mut conn)?;

    let rules = crate::secrets::redaction::snapshot_for_user(&mut conn, session.user_id)?;
    redact_session_metadata(&mut session, &rules);
    for message in &mut recent_messages {
        message.content = rules.redact_agent_content(&message.content);
    }
    Ok(Json(SessionDetailResponse {
        session,
        recent_messages,
    }))
}

pub async fn delete_session(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<EmptyResponse, AppError> {
    crate::auth::require_session_lifecycle_scope(&app_state, &headers, session_id)?;
    let mut conn = app_state.conn()?;

    // Delete remains owner-only — editors can mutate session state but not
    // destroy the row. See `session_access::verify_session_owner` for the
    // sessions.user_id / owner-member-row acceptance rules.
    let session = crate::handlers::session_access::verify_session_owner(
        &mut conn,
        session_id,
        current_user_id,
    )?;

    drop(conn);
    close_session(&app_state, &session).await
}

/// Shared close path for owner and administrator endpoints.
pub(crate) async fn close_session(
    app_state: &AppState,
    session: &crate::models::Session,
) -> Result<EmptyResponse, AppError> {
    let id = session.id;
    let manager = app_state.session_manager.clone();
    let request = app_state
        .with_db(move |conn| {
            super::shared_host_deletion::request(conn, &manager, id, true).map_err(Into::into)
        })
        .await?;
    if let Some(request) = request {
        if let Some(generation) = request.socket_generation {
            app_state
                .session_manager
                .terminate_shared_proxy(id, generation);
        }
        if request.waiting
            || !super::shared_host_deletion::finish_one(app_state, session, request.record_costs)
                .await
        {
            return Ok(EmptyResponse::ACCEPTED);
        }
        return Ok(EmptyResponse::NO_CONTENT);
    }
    archive_and_delete(app_state, session, true, true).await?;
    Ok(EmptyResponse::NO_CONTENT)
}

pub(super) async fn archive_and_delete(
    app_state: &AppState,
    session: &crate::models::Session,
    record_costs: bool,
    stop_personal: bool,
) -> Result<(), AppError> {
    // Close = archive-then-delete. When the archive is enabled, take a final
    // snapshot before destroying the hot rows so the session stays readable in
    // History even if the sweep never got to it (closed before the idle
    // window). Archive failure aborts the close — the same no-data-loss
    // invariant as retention's held trims (`RETENTION_TRIM_HELD`) — so an
    // archive outage never silently discards history. Runs on the blocking
    // pool: the object store blocks on a captured runtime handle.
    if let Some(runtime) = app_state.archive.clone().filter(|_| record_costs) {
        let archive_session = session.clone();
        let pool = app_state.db_pool.clone();
        let archived = tokio::task::spawn_blocking(move || {
            let mut conn = pool
                .get()
                .map_err(|e| AppError::Internal(format!("db pool: {e}")))?;
            Ok::<bool, AppError>(crate::background::ensure_session_archived(
                &mut conn,
                &runtime,
                &archive_session,
            ))
        })
        .await
        .map_err(|e| AppError::Internal(format!("archive task failed: {e}")))??;
        if !archived {
            return Err(AppError::ServiceUnavailable(
                "history archive is unavailable; session was not closed - try again",
            ));
        }
    }

    let session = session.clone();
    let manager = app_state.session_manager.clone();
    app_state
        .with_db(move |conn| {
            if stop_personal {
                manager.disconnect_session(session.id);
                manager.stop_session_on_launcher(
                    session.id,
                    session.launcher_id,
                    Some(session.working_directory.clone()),
                );
            }
            super::helpers::delete_session_with_data(conn, &session, record_costs, &manager)
                .map_err(|error| AppError::Internal(format!("{error:?}")))?;
            manager.broadcast_to_user(&session.user_id, shared::ServerToClient::SessionListChanged);
            Ok(())
        })
        .await
}

pub async fn stop_session(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<EmptyResponse, AppError> {
    crate::auth::require_session_lifecycle_scope(&app_state, &headers, session_id)?;
    let mut conn = app_state.conn()?;

    // Stopping a session is a mutation — viewer-role members must not be
    // able to terminate sessions they only have read access to. The helper
    // also accepts the session's `sessions.user_id` owner row, so owners
    // without a `session_members` row still work.
    let session = crate::handlers::session_access::verify_session_mutator(
        &mut conn,
        session_id,
        current_user_id,
    )?;

    super::session_stop::persist_and_stop(&mut conn, &app_state.session_manager, &session)?;

    Ok(EmptyResponse::ACCEPTED)
}

pub async fn pause_session(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<EmptyResponse, AppError> {
    crate::auth::require_session_lifecycle_scope(&app_state, &headers, session_id)?;
    let mut conn = app_state.conn()?;
    crate::handlers::session_access::verify_session_mutator(
        &mut conn,
        session_id,
        current_user_id,
    )?;

    if super::shared_dispatch::pause_connected_shared_worker(
        &mut conn,
        &app_state.session_manager,
        session_id,
    )? {
        return Ok(EmptyResponse::ACCEPTED);
    }
    crate::db::session_lifecycle::pause(&mut conn, session_id)?;

    app_state.session_manager.disconnect_session(session_id);
    app_state
        .session_manager
        .pause_session_on_launcher(session_id);

    Ok(EmptyResponse::ACCEPTED)
}

pub async fn resume_session(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<EmptyResponse, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let mut conn = app_state.conn()?;
    let session = crate::handlers::session_access::verify_session_mutator(
        &mut conn,
        session_id,
        current_user_id,
    )?;

    if session.status == SessionStatus::Replaced.as_str() {
        return Err(AppError::Conflict("Session has been replaced"));
    }

    if super::shared_dispatch::resume(&mut conn, &session, current_user_id)? {
        return Ok(EmptyResponse::ACCEPTED);
    }
    let launcher_id = resolve_resume_launcher(&app_state, &session)
        .ok_or(AppError::NotFound("Launcher not connected"))?;

    if session.history_restore.is_some()
        && !app_state
            .session_manager
            .launcher_supports_capability(launcher_id, shared::LAUNCHER_CAPABILITY_HISTORY_RESTORE)
    {
        return Err(AppError::BadRequest(
            "Update this launcher to resume a session restored from History",
        ));
    }
    let auth_token = crate::handlers::launchers::mint_launch_token(&app_state, session.user_id)?;
    let request_id = Uuid::new_v4();
    let claude_args = session.claude_args.0.clone();
    let agent_type = shared::AgentType::parse_or_default(&session.agent_type);

    let history_restore = crate::handlers::history_restore::launch_recipe(&session)?;
    if crate::db::session_lifecycle::resume(&mut conn, session_id)? == 0 {
        return Err(AppError::Conflict("Session has been replaced"));
    }

    let launch_msg = shared::ServerToLauncher::LaunchSession {
        launch_epoch: None,
        plugin_selection: None,
        history_restore: history_restore.map(Box::new),
        request_id,
        user_id: session.user_id,
        auth_token,
        working_directory: session.working_directory.clone(),
        session_name: Some(session.session_name.clone()),
        claude_args,
        agent_type,
        scheduled_task_id: session.scheduled_task_id,
        resume_session_id: Some(session.id),
        // Resuming an existing session: run in its recorded working directory,
        // never create a new worktree.
        resume: Some(true),
        create_worktree: false,
        worktree_branch: None,
        scratch_worktree: false,
        fork_from_session_id: None,
        fork_point_turn_id: None,
    };

    if !app_state
        .session_manager
        .send_to_launcher(&launcher_id, launch_msg)
    {
        let _ = crate::db::session_lifecycle::cancel_resume(&mut conn, session_id);
        return Err(AppError::Internal(
            "Failed to send resume request to launcher".to_string(),
        ));
    }

    Ok(EmptyResponse::ACCEPTED)
}

fn resolve_resume_launcher(app_state: &AppState, session: &Session) -> Option<Uuid> {
    if let Some(launcher_id) = session.launcher_id {
        if app_state
            .session_manager
            .launcher_owner(launcher_id)
            .is_some_and(|owner| owner == session.user_id)
        {
            return Some(launcher_id);
        }
    }

    app_state
        .session_manager
        .find_launcher_for_user_host(session.user_id, &session.hostname)
}

// ============================================================================
// Session Member Management
// ============================================================================

/// User info selected from joined query
#[derive(Debug, Queryable)]
struct UserBasicInfo {
    id: Uuid,
    email: String,
    name: Option<String>,
    nickname: Option<String>,
}

/// Validate a member role supplied by the caller
fn validate_member_role(role: SessionRole) -> Result<(), AppError> {
    if !role.is_assignable_member_role() {
        return Err(AppError::BadRequest("Invalid role"));
    }
    Ok(())
}

fn ensure_member_not_existing(member_exists: bool) -> Result<(), AppError> {
    if member_exists {
        return Err(AppError::BadRequest("User is already a member"));
    }
    Ok(())
}

fn ensure_owner_not_self_removal(
    is_owner: bool,
    current_user_id: Uuid,
    target_user_id: Uuid,
) -> Result<(), AppError> {
    if is_owner && current_user_id == target_user_id {
        return Err(AppError::BadRequest("Owner cannot remove themselves"));
    }
    Ok(())
}

fn ensure_not_self_role_change(
    current_user_id: Uuid,
    target_user_id: Uuid,
) -> Result<(), AppError> {
    if current_user_id == target_user_id {
        return Err(AppError::BadRequest("Cannot change own role"));
    }
    Ok(())
}

/// List all members of a session
pub async fn list_session_members(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
) -> Result<Json<SessionMembersResponse>, AppError> {
    let mut conn = app_state.conn()?;

    use crate::schema::{session_members, users};

    session_members::table
        .filter(session_members::session_id.eq(session_id))
        .filter(session_members::user_id.eq(current_user_id))
        .first::<SessionMember>(&mut conn)
        .optional()?
        .ok_or(AppError::NotFound("Session not found"))?;

    let members: Vec<(SessionMember, UserBasicInfo)> = session_members::table
        .inner_join(users::table.on(users::id.eq(session_members::user_id)))
        .filter(session_members::session_id.eq(session_id))
        .select((
            SessionMember::as_select(),
            (users::id, users::email, users::name, users::nickname),
        ))
        .load(&mut conn)?;

    let member_infos = members
        .into_iter()
        .map(|(member, user)| SessionMemberInfo {
            user_id: user.id,
            // Prefer the member's chosen nickname for the label; email stays
            // shown alongside so the row still maps to a person (#1485).
            name: crate::handlers::helpers::preferred_name(
                user.nickname.as_deref(),
                user.name.as_deref(),
            ),
            email: user.email,
            role: member.role.parse().unwrap_or(SessionRole::Unknown),
            created_at: member.created_at,
        })
        .collect();

    Ok(Json(SessionMembersResponse {
        members: member_infos,
    }))
}

/// Add a member to a session (owner only)
pub async fn add_session_member(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path(session_id): Path<Uuid>,
    Json(req): Json<AddMemberRequest>,
) -> Result<EmptyResponse, AppError> {
    validate_member_role(req.role)?;

    let mut conn = app_state.conn()?;

    use crate::schema::{session_members, users};

    crate::handlers::session_access::verify_owner_membership(
        &mut conn,
        session_id,
        current_user_id,
    )?;

    let target_user_id: Uuid = users::table
        .filter(users::email.eq(&req.email))
        .select(users::id)
        .first(&mut conn)
        .optional()?
        .ok_or(AppError::NotFound("User not found"))?;

    let existing = session_members::table
        .filter(session_members::session_id.eq(session_id))
        .filter(session_members::user_id.eq(target_user_id))
        .first::<SessionMember>(&mut conn)
        .optional()?;

    ensure_member_not_existing(existing.is_some())?;

    let new_member = NewSessionMember {
        session_id,
        user_id: target_user_id,
        role: req.role.as_str().to_string(),
    };

    conn.transaction::<_, AppError, _>(|conn| {
        diesel::insert_into(session_members::table)
            .values(&new_member)
            .execute(conn)?;
        crate::audit::session_access(
            conn,
            current_user_id,
            session_id,
            crate::audit::SessionAccess::MemberAdded(target_user_id),
        )
    })?;

    Ok(EmptyResponse::CREATED)
}

/// Remove a member from a session
/// Owner can remove anyone; non-owner can only remove themselves (leave)
pub async fn remove_session_member(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path((session_id, target_user_id)): Path<(Uuid, Uuid)>,
) -> Result<EmptyResponse, AppError> {
    let mut conn = app_state.conn()?;

    use crate::schema::session_members;

    let current_membership = session_members::table
        .filter(session_members::session_id.eq(session_id))
        .filter(session_members::user_id.eq(current_user_id))
        .first::<SessionMember>(&mut conn)
        .optional()?
        .ok_or(AppError::NotFound("Session not found"))?;

    let is_owner = current_membership
        .role
        .parse::<SessionRole>()
        .is_ok_and(SessionRole::can_manage_members);

    if !is_owner && current_user_id != target_user_id {
        return Err(AppError::Forbidden);
    }

    ensure_owner_not_self_removal(is_owner, current_user_id, target_user_id)?;

    conn.transaction::<_, AppError, _>(|conn| {
        let deleted = diesel::delete(
            session_members::table
                .filter(session_members::session_id.eq(session_id))
                .filter(session_members::user_id.eq(target_user_id)),
        )
        .execute(conn)?;

        if deleted == 0 {
            return Err(AppError::NotFound("Member not found"));
        }
        crate::audit::session_access(
            conn,
            current_user_id,
            session_id,
            crate::audit::SessionAccess::MemberRemoved(target_user_id),
        )
    })?;

    Ok(EmptyResponse::NO_CONTENT)
}

/// Update a member's role (owner only)
pub async fn update_session_member_role(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(current_user_id): CurrentUserId,
    Path((session_id, target_user_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<UpdateMemberRoleRequest>,
) -> Result<EmptyResponse, AppError> {
    validate_member_role(req.role)?;

    let mut conn = app_state.conn()?;

    use crate::schema::session_members;

    crate::handlers::session_access::verify_owner_membership(
        &mut conn,
        session_id,
        current_user_id,
    )?;

    ensure_not_self_role_change(current_user_id, target_user_id)?;

    conn.transaction::<_, AppError, _>(|conn| {
        let updated = diesel::update(
            session_members::table
                .filter(session_members::session_id.eq(session_id))
                .filter(session_members::user_id.eq(target_user_id)),
        )
        .set(session_members::role.eq(req.role.as_str()))
        .execute(conn)?;

        if updated == 0 {
            return Err(AppError::NotFound("Member not found"));
        }
        crate::audit::session_access(
            conn,
            current_user_id,
            session_id,
            crate::audit::SessionAccess::MemberRoleChanged(target_user_id),
        )
    })?;

    Ok(EmptyResponse::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn archive_close_works_with_one_database_connection() {
        let Some(shared) = crate::test_support::shared_pool() else {
            return;
        };
        let (user, session) = {
            let mut conn = shared.get().unwrap();
            let user = crate::test_support::insert_user(&mut conn, "single-slot-close");
            let session =
                crate::test_support::insert_session(&mut conn, user.id, "single-slot-close");
            (user, session)
        };
        let pool = diesel::r2d2::Pool::builder()
            .max_size(1)
            .connection_timeout(std::time::Duration::from_secs(1))
            .build(diesel::r2d2::ConnectionManager::new(
                std::env::var("DATABASE_URL").unwrap(),
            ))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::test_support::test_app_state(pool.into());
        state.archive = Some(Arc::new(
            crate::archive::ArchiveRuntime::new(crate::archive::ArchiveConfig {
                backend: crate::archive::ArchiveBackendConfig::Local {
                    root: dir.path().to_path_buf(),
                },
                transcripts: true,
                media: false,
            })
            .unwrap(),
        ));

        delete_session(
            State(Arc::new(state)),
            CurrentUserId(user.id),
            Path(session.id),
            axum::http::HeaderMap::new(),
        )
        .await
        .unwrap();
        assert!(dir
            .path()
            .join(crate::archive::manifest_key(user.id, session.id))
            .is_file());

        let mut conn = shared.get().unwrap();
        use crate::schema::{sessions, users};
        assert!(sessions::table
            .find(session.id)
            .first::<Session>(&mut conn)
            .optional()
            .unwrap()
            .is_none());
        diesel::delete(users::table.find(user.id))
            .execute(&mut conn)
            .unwrap();
    }

    #[test]
    fn invalid_member_role_validation_is_bad_request() {
        let err = validate_member_role(SessionRole::Owner).unwrap_err();
        assert!(matches!(err, AppError::BadRequest("Invalid role")));
    }

    #[test]
    fn duplicate_member_validation_is_bad_request() {
        let err = ensure_member_not_existing(true).unwrap_err();
        assert!(matches!(
            err,
            AppError::BadRequest("User is already a member")
        ));
    }

    #[test]
    fn owner_self_removal_validation_is_bad_request() {
        let user_id = Uuid::nil();
        let err = ensure_owner_not_self_removal(true, user_id, user_id).unwrap_err();
        assert!(matches!(
            err,
            AppError::BadRequest("Owner cannot remove themselves")
        ));
    }

    #[test]
    fn self_role_change_validation_is_bad_request() {
        let user_id = Uuid::nil();
        let err = ensure_not_self_role_change(user_id, user_id).unwrap_err();
        assert!(matches!(
            err,
            AppError::BadRequest("Cannot change own role")
        ));
    }

    /// A fully-populated `Session`. Every field is listed explicitly on purpose:
    /// because `SessionWithRole` flattens the whole model onto the wire, a new
    /// DB column silently becomes a new `/api/sessions` field, so a new column
    /// must break this fixture's compile and force a wire-shape review (#1456).
    fn sample_session(launcher_version: Option<&str>) -> Session {
        let ts = chrono::NaiveDate::from_ymd_opt(2026, 7, 29)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        Session {
            history_restore: None,
            spawned_by: None,
            spawn_depth: 1,
            spawn_idle_timeout_seconds: None,
            spawn_stop_on_parent_end: false,
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            session_name: "session".to_string(),
            session_key: "key".to_string(),
            working_directory: "/repo".to_string(),
            status: SessionStatus::Active.as_str().to_string(),
            last_activity: ts,
            created_at: ts,
            updated_at: ts,
            git_branch: None,
            total_cost_usd: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            client_version: None,
            input_seq: 0,
            hostname: "host".to_string(),
            launcher_id: None,
            pr_url: None,
            agent_type: "claude".to_string(),
            repo_url: None,
            scheduled_task_id: None,
            paused: false,
            claude_args: crate::models::JsonVec::default(),
            launch_failure_count: 0,
            last_launch_attempt_at: None,
            launch_lease_until: None,
            open_prs: crate::models::JsonVec::default(),
            archived_at: None,
            last_model: None,
            launcher_version: launcher_version.map(str::to_string),
            forked_from_session_id: None,
            fork_point_turn_id: None,
            fork_launch_pending: false,
            fork_create_worktree: false,
            last_messaged_at: "2026-08-29T00:00:00".parse().unwrap(),
        }
    }

    /// Regression guard for #1454/#1456. `/api/sessions` flattens the whole
    /// `Session` model onto the wire, and the frontend rejects duplicate JSON
    /// keys. A duplicate `launcher_version` (a DB column colliding with the
    /// explicit live-value field) emptied the entire session list in prod — but
    /// only when a launcher was connected (`launcher_version = Some`), the one
    /// case the test suite never exercised. Round-trip the launcher-connected
    /// shape through the real frontend type so any such collision fails CI
    /// rather than a user's browser.
    #[test]
    fn sessions_response_roundtrips_with_launcher_version_present() {
        use shared::api::SessionsResponse;

        let response = SessionListResponse {
            sessions: vec![SessionWithRole {
                session: sample_session(Some("2.13.1000")),
                my_role: SessionRole::Owner,
            }],
        };

        let json = serde_json::to_string(&response).expect("serialize");
        let parsed: SessionsResponse =
            serde_json::from_str(&json).expect("frontend must parse /api/sessions cleanly");

        assert_eq!(parsed.sessions.len(), 1);
        let info = &parsed.sessions[0];
        assert_eq!(info.launcher_version.as_deref(), Some("2.13.1000"));
        assert!(matches!(info.status, SessionStatus::Active));
        assert!(matches!(info.my_role, SessionRole::Owner));
    }

    #[tokio::test]
    async fn resume_session_rejects_replaced_session() {
        use crate::schema::{sessions, users};
        use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

        let Some(pool) = shared_pool() else {
            return;
        };
        let state = Arc::new(test_app_state(pool));
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "resume-replaced");
        let session = insert_session(&mut conn, owner.id, "resume-replaced");
        crate::db::session_lifecycle::pause(&mut conn, session.id).unwrap();
        crate::db::session_lifecycle::mark_replaced(&mut conn, session.id).unwrap();

        let err = resume_session(
            State(state.clone()),
            CurrentUserId(owner.id),
            Path(session.id),
            axum::http::HeaderMap::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::Conflict(_)));

        let row = sessions::table
            .find(session.id)
            .select((sessions::status, sessions::paused))
            .first::<(String, bool)>(&mut conn)
            .unwrap();
        assert_eq!(row, (SessionStatus::Replaced.as_str().to_string(), true));

        let _ = diesel::delete(sessions::table.find(session.id)).execute(&mut conn);
        let _ = diesel::delete(users::table.find(owner.id)).execute(&mut conn);
    }
}
