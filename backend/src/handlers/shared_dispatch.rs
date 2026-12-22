//! Durable desired state for Kubernetes workers. Admission and reservations share a DB transaction.
use crate::{
    db::session_lifecycle::{create_desired_session, DesiredSessionDraft},
    errors::AppError,
    models::Session,
    AppState,
};
use diesel::{
    prelude::*,
    sql_types::{BigInt, Bool, Text, Uuid as SqlUuid},
};
use shared::api::{LaunchRequest, LaunchResponse};
use uuid::Uuid;

#[derive(QueryableByName)]
struct Count {
    #[diesel(sql_type = BigInt)]
    n: i64,
}
#[derive(QueryableByName)]
struct Host {
    #[diesel(sql_type = SqlUuid)]
    id: Uuid,
}

pub(super) fn is_shared_host(conn: &mut PgConnection, host: Uuid) -> QueryResult<bool> {
    diesel::sql_query("SELECT id FROM shared_hosts WHERE id=$1")
        .bind::<SqlUuid, _>(host)
        .get_result::<Host>(conn)
        .optional()
        .map(|row| row.is_some())
}

fn admit(conn: &mut PgConnection, user: Uuid, host: Uuid) -> Result<(), AppError> {
    let admission = super::shared_hosts::authorize_launch(conn, user, host)?;
    let count = diesel::sql_query(
        "SELECT count(*) AS n FROM shared_host_sessions WHERE host_id=$1 AND desired_running",
    )
    .bind::<SqlUuid, _>(host)
    .get_result::<Count>(conn)?
    .n;
    if count >= i64::from(admission.max_sessions) {
        return Err(AppError::Conflict("Shared computer is at capacity"));
    }
    Ok(())
}

pub(super) fn launch(
    state: &AppState,
    user: Uuid,
    host: Uuid,
    req: &LaunchRequest,
    child: Option<&super::session_spawn::ChildLaunch>,
) -> Result<LaunchResponse, AppError> {
    if child.is_some() {
        return Err(AppError::BadRequest(
            "Child launches on a shared computer require an explicit worker admission",
        ));
    }
    let mut conn = state.conn()?;
    enqueue(&mut conn, user, host, req)
}
pub(crate) fn enqueue(
    conn: &mut PgConnection,
    user: Uuid,
    host: Uuid,
    req: &LaunchRequest,
) -> Result<LaunchResponse, AppError> {
    if req.launch.working_directory != "/workspace"
        || !req.launch.claude_args.is_empty()
        || req.create_worktree
        || !matches!(req.launch.worktree, shared::WorktreeMode::None)
        || req.plugin_selection.is_some()
    {
        return Err(AppError::BadRequest(
            "Shared computers launch isolated sessions in /workspace with managed agent settings",
        ));
    }
    let id = Uuid::new_v4();
    let name = req
        .name
        .as_deref()
        .or(req.launch.session_name.as_deref())
        .and_then(shared::strings::trimmed_non_blank)
        .unwrap_or("Workspace")
        .to_owned();
    conn.transaction::<_, AppError, _>(|conn| {
        admit(conn, user, host)?;
        create_desired_session(
            conn,
            DesiredSessionDraft {
                session_id: id,
                user_id: user,
                working_directory: "/workspace".into(),
                session_name: name,
                hostname: format!("shared-{host}"),
                launcher_id: Some(host),
                client_version: None,
                launcher_version: None,
                agent_type: req.launch.agent_type,
                claude_args: vec![],
                forked_from_session_id: None,
                fork_point_turn_id: None,
                fork_create_worktree: false,
            },
        )?;
        diesel::sql_query("INSERT INTO shared_host_sessions(session_id,host_id) VALUES ($1,$2)")
            .bind::<SqlUuid, _>(id)
            .bind::<SqlUuid, _>(host)
            .execute(conn)?;
        Ok(())
    })?;
    Ok(LaunchResponse {
        request_id: Uuid::new_v4(),
        session_id: id,
    })
}

pub(crate) fn stop(conn: &mut PgConnection, session: Uuid) -> QueryResult<usize> {
    super::shared_dispatch_schedules::finish_session(
        conn,
        session,
        shared::api::ScheduledRunOutcome::Cancelled,
        None,
    )?;
    diesel::sql_query("UPDATE proxy_auth_tokens SET revoked=true WHERE id=(SELECT token_id FROM shared_host_sessions WHERE session_id=$1 FOR UPDATE)").bind::<SqlUuid,_>(session).execute(conn)?;
    diesel::sql_query("UPDATE shared_host_sessions SET desired_running=false,generation=generation+1,token_id=NULL WHERE session_id=$1 AND desired_running").bind::<SqlUuid,_>(session).execute(conn)
}

pub(super) fn resume(
    conn: &mut PgConnection,
    session: &Session,
    actor: Uuid,
) -> Result<bool, AppError> {
    let host =
        diesel::sql_query("SELECT host_id AS id FROM shared_host_sessions WHERE session_id=$1")
            .bind::<SqlUuid, _>(session.id)
            .get_result::<Host>(conn)
            .optional()?;
    let Some(host) = host else { return Ok(false) };
    conn.transaction::<_,AppError,_>(|conn|{
        if actor!=session.user_id{return Err(AppError::Forbidden);}
        admit(conn,actor,host.id)?;
        if crate::db::session_lifecycle::resume(conn,session.id)?==0{return Err(AppError::Conflict("Session has been replaced"))}
        diesel::sql_query("UPDATE shared_host_sessions SET desired_running=true,resume=true,generation=generation+1 WHERE session_id=$1 AND NOT desired_running").bind::<SqlUuid,_>(session.id).execute(conn)?;
        Ok(true)
    })
}

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use diesel::sql_types::Nullable;
use shared::api::shared_worker::*;
use std::sync::Arc;

#[derive(QueryableByName)]
struct WorkerRow {
    #[diesel(sql_type=SqlUuid)]
    session_id: Uuid,
    #[diesel(sql_type=SqlUuid)]
    user_id: Uuid,
    #[diesel(sql_type=BigInt)]
    generation: i64,
    #[diesel(sql_type=Bool)]
    desired_running: bool,
    #[diesel(sql_type=Bool)]
    resume: bool,
    #[diesel(sql_type=Text)]
    agent_type: String,
    #[diesel(sql_type=Text)]
    session_name: String,
    #[diesel(sql_type=Nullable<SqlUuid>)]
    token_id: Option<Uuid>,
}
const WORKERS:&str="SELECT w.session_id,w.generation,w.desired_running,w.resume,w.token_id,s.user_id,s.agent_type,s.session_name FROM shared_host_sessions w JOIN sessions s ON s.id=w.session_id WHERE w.host_id=$1";

fn authenticate(conn: &mut PgConnection, host: Uuid, headers: &HeaderMap) -> Result<(), AppError> {
    let bearer = crate::auth::bearer_token(headers).ok_or(AppError::Unauthorized)?;
    if super::shared_hosts::authenticate_machine(conn, bearer)? != host {
        return Err(AppError::Forbidden);
    }
    Ok(())
}

pub async fn reconcile(
    State(state): State<Arc<AppState>>,
    Path(host): Path<Uuid>,
    headers: HeaderMap,
    Json(report): Json<SharedWorkerReconcile>,
) -> Result<Json<SharedWorkerSnapshot>, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                authenticate(conn, host, &headers)?;
                let machine = super::shared_hosts::record_machine_heartbeat(conn, host)?;
                let _ = report;
                super::shared_dispatch_schedules::reconcile(conn, host)?;
                let workers = diesel::sql_query(WORKERS)
                    .bind::<SqlUuid, _>(host)
                    .load::<WorkerRow>(conn)?
                    .into_iter()
                    .map(|w| SharedWorkerSpec {
                        session_id: w.session_id,
                        user_id: w.user_id,
                        generation: w.generation,
                        agent_type: shared::AgentType::parse_or_default(&w.agent_type),
                        desired_running: w.desired_running,
                        resume: w.resume,
                        session_name: w.session_name,
                    })
                    .collect();
                Ok(Json(SharedWorkerSnapshot {
                    draining: machine.draining,
                    max_sessions: machine.max_sessions,
                    workers,
                }))
            })
        })
        .await
}

fn locked(
    conn: &mut PgConnection,
    host: Uuid,
    session: Uuid,
    generation: i64,
) -> Result<WorkerRow, AppError> {
    let w = diesel::sql_query(format!("{WORKERS} AND w.session_id=$2 FOR UPDATE OF w"))
        .bind::<SqlUuid, _>(host)
        .bind::<SqlUuid, _>(session)
        .get_result::<WorkerRow>(conn)
        .optional()?
        .ok_or(AppError::NotFound("Worker"))?;
    if generation != w.generation {
        return Err(AppError::Conflict("Worker generation changed"));
    }
    Ok(w)
}

pub async fn claim(
    State(state): State<Arc<AppState>>,
    Path((host, session)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(req): Json<SharedWorkerClaim>,
) -> Result<Json<SharedWorkerCredential>, AppError> {
    let (credential, replaced) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                authenticate(conn, host, &headers)?;
                let w = locked(conn, host, session, req.generation)?;
                if !w.desired_running {
                    return Err(AppError::Forbidden);
                }
                super::shared_hosts::authorize_worker_user(conn, w.user_id, host).map_err(|e| {
                    match e {
                        AppError::NotFound(_) => AppError::Forbidden,
                        other => other,
                    }
                })?;
                if let Some(prior) = w.token_id {
                    use crate::schema::proxy_auth_tokens as t;
                    diesel::update(t::table.find(prior))
                        .set(t::revoked.eq(true))
                        .execute(conn)?;
                }
                let token =
                    super::proxy_tokens::issue_shared_worker_token(conn, w.user_id, session)?;
                diesel::sql_query(
                    "UPDATE shared_host_sessions SET token_id=$2 WHERE session_id=$1",
                )
                .bind::<SqlUuid, _>(session)
                .bind::<SqlUuid, _>(token.row_id)
                .execute(conn)?;
                Ok((
                    SharedWorkerCredential {
                        auth_token: token.token,
                    },
                    w.token_id.is_some(),
                ))
            })
        })
        .await?;
    if replaced {
        state.session_manager.disconnect_session(session);
    }
    Ok(Json(credential))
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    Path((host, session)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(req): Json<SharedWorkerStatus>,
) -> Result<super::responses::EmptyResponse, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                authenticate(conn, host, &headers)?;
                let w = locked(conn, host, session, req.generation)?;
                if matches!(
                    req.status,
                    SharedWorkerPhase::Stopped | SharedWorkerPhase::Failed
                ) && w.desired_running
                {
                    super::shared_dispatch_schedules::finish_session(
                        conn,
                        session,
                        if matches!(req.status, SharedWorkerPhase::Failed)
                            || req.exit_code.is_some_and(|c| c != 0)
                        {
                            shared::api::ScheduledRunOutcome::Crashed
                        } else {
                            shared::api::ScheduledRunOutcome::Finished
                        },
                        req.exit_code,
                    )?;
                    crate::db::session_lifecycle::pause(conn, session)?;
                }
                Ok(super::responses::EmptyResponse::NO_CONTENT)
            })
        })
        .await
}
