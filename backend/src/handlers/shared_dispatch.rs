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

fn ensure_capacity(conn: &mut PgConnection, host: Uuid, max_sessions: i32) -> Result<(), AppError> {
    let count = diesel::sql_query(
        "SELECT count(*) AS n FROM shared_host_sessions WHERE host_id=$1 AND (desired_running OR phase='stopping')",
    )
    .bind::<SqlUuid, _>(host)
    .get_result::<Count>(conn)?
    .n;
    if count >= i64::from(max_sessions) {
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
        let admission = super::shared_hosts::authorize_launch(conn, user, host)?;
        ensure_capacity(conn, host, admission.max_sessions)?;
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
    use crate::schema::{proxy_auth_tokens as tokens, shared_host_sessions as workers};
    let worker = workers::table
        .find(session)
        .filter(workers::desired_running.eq(true))
        .select(workers::token_id)
        .for_update()
        .first::<Option<Uuid>>(conn)
        .optional()?;
    let Some(prior) = worker else {
        return Ok(0);
    };
    super::shared_dispatch_schedules::finish_session(
        conn,
        session,
        shared::api::ScheduledRunOutcome::Cancelled,
        None,
    )?;
    if let Some(id) = prior {
        diesel::update(tokens::table.find(id))
            .set(tokens::revoked.eq(true))
            .execute(conn)?;
    }
    diesel::update(workers::table.find(session))
        .set((
            workers::phase.eq(if prior.is_some() {
                "stopping"
            } else {
                "stopped"
            }),
            workers::desired_running.eq(false),
            workers::generation.eq(workers::generation + 1),
            workers::token_id.eq(None::<Uuid>),
        ))
        .execute(conn)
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
    use crate::schema::shared_host_sessions as workers;
    conn.transaction::<_, AppError, _>(|conn| {
        if actor != session.user_id {
            return Err(AppError::Forbidden);
        }
        let admission = super::shared_hosts::authorize_launch(conn, actor, host.id)?;
        let active = workers::table
            .find(session.id)
            .select(workers::desired_running)
            .for_update()
            .first::<bool>(conn)?;
        if active {
            return Ok(true);
        }
        ensure_capacity(conn, host.id, admission.max_sessions)?;
        if crate::db::session_lifecycle::resume(conn, session.id)? == 0 {
            return Err(AppError::Conflict("Session has been replaced"));
        }
        diesel::update(workers::table.find(session.id))
            .set((
                workers::phase.eq("pending"),
                workers::failure_reason.eq(None::<String>),
                workers::desired_running.eq(true),
                workers::resume.eq(true),
                workers::generation.eq(workers::generation + 1),
            ))
            .execute(conn)?;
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

/// A mounted worker Secret is immutable for one pod generation. Advance expired
/// leases under the host lock so the controller replaces that pod before claiming
/// another credential. A keep-running revocation cannot authorize a replacement.
fn expire_credentials(
    conn: &mut PgConnection,
    host: Uuid,
    online: &std::collections::HashSet<Uuid>,
) -> Result<Vec<Uuid>, AppError> {
    #[derive(QueryableByName)]
    struct Expired {
        #[diesel(sql_type=SqlUuid)]
        session_id: Uuid,
        #[diesel(sql_type=SqlUuid)]
        user_id: Uuid,
        #[diesel(sql_type=SqlUuid)]
        token_id: Uuid,
    }
    let expired=diesel::sql_query("SELECT w.session_id,s.user_id,w.token_id FROM shared_host_sessions w
            JOIN sessions s ON s.id=w.session_id JOIN proxy_auth_tokens t ON t.id=w.token_id
            WHERE w.host_id=$1 AND w.desired_running AND t.expires_at <= CURRENT_TIMESTAMP AT TIME ZONE 'UTC' FOR UPDATE OF w")
        .bind::<SqlUuid,_>(host).load::<Expired>(conn)?;
    let mut replaced = Vec::new();
    for e in expired {
        match super::shared_hosts::authorize_worker_user(conn, e.user_id, host) {
            Ok(()) => {
                use crate::schema::proxy_auth_tokens as t;
                diesel::update(t::table.find(e.token_id))
                    .set(t::revoked.eq(true))
                    .execute(conn)?;
                diesel::sql_query("UPDATE shared_host_sessions SET generation=generation+1,token_id=NULL,resume=true,phase='pending' WHERE session_id=$1").bind::<SqlUuid,_>(e.session_id).execute(conn)?;
                replaced.push(e.session_id);
            }
            Err(AppError::NotFound(_) | AppError::Forbidden) => {
                if !online.contains(&e.session_id) {
                    crate::db::session_lifecycle::pause(conn, e.session_id)?;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(replaced)
}

pub async fn reconcile(
    State(state): State<Arc<AppState>>,
    Path(host): Path<Uuid>,
    headers: HeaderMap,
    Json(report): Json<SharedWorkerReconcile>,
) -> Result<Json<SharedWorkerSnapshot>, AppError> {
    let online = state
        .session_manager
        .registered_session_keys()
        .into_iter()
        .collect();
    let (snapshot, replaced) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                super::shared_hosts::authenticate_controller(conn, host, &headers)?;
                let machine =
                    super::shared_hosts::record_machine_heartbeat(conn, host, report.running)?;
                let replaced = expire_credentials(conn, host, &online)?;
                super::shared_dispatch_schedules::reconcile(conn, host)?;
                let workers = diesel::sql_query(format!(
                    "{WORKERS} AND (w.desired_running OR w.phase='stopping')"
                ))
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
                Ok((
                    SharedWorkerSnapshot {
                        draining: machine.draining,
                        max_sessions: machine.max_sessions,
                        restart_generation: machine.restart_generation,
                        workers,
                    },
                    replaced,
                ))
            })
        })
        .await?;
    for session in replaced {
        state.session_manager.disconnect_session(session);
    }
    Ok(Json(snapshot))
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
    use crate::schema::proxy_auth_tokens as t;
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                super::shared_hosts::authenticate_controller(conn, host, &headers)?;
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
                let expires_at = if let Some(prior) = w.token_id {
                    t::table
                        .find(prior)
                        .filter(t::session_id.eq(session))
                        .filter(t::token_hash.eq(crate::jwt::hash_token(&req.auth_token)))
                        .filter(t::expires_at.gt(chrono::Utc::now().naive_utc()))
                        .filter(t::revoked.eq(false))
                        .select(t::expires_at)
                        .first::<Option<chrono::NaiveDateTime>>(conn)
                        .optional()?
                        .flatten()
                        .ok_or(AppError::Conflict(
                            "This worker generation already has a different or expired credential",
                        ))?
                        .and_utc()
                } else {
                    let issued = super::proxy_tokens::issue_shared_worker_token(
                        conn,
                        w.user_id,
                        session,
                        &req.auth_token,
                    )?;
                    diesel::sql_query(
                        "UPDATE shared_host_sessions SET token_id=$2 WHERE session_id=$1",
                    )
                    .bind::<SqlUuid, _>(session)
                    .bind::<SqlUuid, _>(issued.row_id)
                    .execute(conn)?;
                    issued
                        .expires_at
                        .ok_or(AppError::Internal("Worker credential must expire".into()))?
                };
                Ok(Json(SharedWorkerCredential {
                    auth_token: req.auth_token,
                    expires_at,
                }))
            })
        })
        .await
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
                super::shared_hosts::authenticate_controller(conn, host, &headers)?;
                let w = locked(conn, host, session, req.generation)?;
                let phase=match req.status {
                    SharedWorkerPhase::Pending=>"pending",
                    SharedWorkerPhase::Running=>"running",
                    SharedWorkerPhase::Stopped=>"stopped",
                    SharedWorkerPhase::Failed=>"failed"
                };
                if !w.desired_running && matches!(req.status,SharedWorkerPhase::Running|SharedWorkerPhase::Pending) {
                    return Err(AppError::Conflict("Worker stop has been requested"));
                }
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
                // Persist only a bounded operational category; provider output can contain credentials.
                let reason=matches!(req.status,SharedWorkerPhase::Failed).then(||match req.reason.as_deref() {
                    Some("OOMKilled")=>"Memory limit exceeded",
                    Some("ImagePullBackOff"|"ErrImagePull")=>"Could not pull worker image",
                    Some("Unschedulable"|"FailedScheduling")=>"No capacity to schedule pod",
                    Some("CreateContainerConfigError")=>"Worker configuration failed",
                    _=>"Worker process failed",
                });
                diesel::sql_query("UPDATE shared_host_sessions SET phase=$2,failure_reason=$3 WHERE session_id=$1")
                    .bind::<SqlUuid,_>(session).bind::<Text,_>(phase).bind::<Nullable<Text>,_>(reason).execute(conn)?;
                Ok(super::responses::EmptyResponse::NO_CONTENT)
            })
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{insert_user, shared_pool, test_app_state};

    fn request(host: Uuid) -> LaunchRequest {
        LaunchRequest {
            launch: shared::LaunchSpec {
                working_directory: "/workspace".into(),
                session_name: None,
                claude_args: vec![],
                agent_type: shared::AgentType::Codex,
                worktree: shared::WorktreeMode::None,
            },
            launcher_id: Some(host),
            name: Some("Scratchpad".into()),
            create_worktree: false,
            plugin_selection: None,
        }
    }

    fn host(conn: &mut PgConnection, owner: Uuid, token: &str) -> Uuid {
        diesel::sql_query("INSERT INTO shared_hosts (owner_user_id,name,max_sessions,machine_token_hash) VALUES ($1,'Test workspace',1,$2) RETURNING id")
        .bind::<SqlUuid,_>(owner).bind::<Text,_>(crate::jwt::hash_token(token)).get_result::<Host>(conn).unwrap().id
    }

    #[tokio::test]
    async fn shared_workers_preserve_tenant_scope_and_generation_across_restarts() {
        let Some(pool) = shared_pool() else { return };
        let state = Arc::new(test_app_state(pool.clone()));
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "shared-dispatch-owner").id;
        let outsider = insert_user(&mut conn, "shared-dispatch-outsider").id;
        let machine = format!(
            "ap_machine_{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let h = host(&mut conn, owner, &machine);
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {machine}").parse().unwrap(),
        );
        let req = request(h);
        assert!(enqueue(&mut conn, outsider, h, &req).is_err());
        let mut unsafe_req = req.clone();
        unsafe_req
            .launch
            .claude_args
            .push("--dangerously-skip-permissions".into());
        assert!(enqueue(&mut conn, owner, h, &unsafe_req).is_err());
        let id = enqueue(&mut conn, owner, h, &req).unwrap().session_id;
        assert!(matches!(
            enqueue(&mut conn, owner, h, &req),
            Err(AppError::Conflict(_))
        ));
        let report = || {
            Json(SharedWorkerReconcile {
                controller_version: "test".into(),
                running: 0,
            })
        };
        assert!(reconcile(
            State(state.clone()),
            Path(Uuid::new_v4()),
            headers.clone(),
            report()
        )
        .await
        .is_err());
        let snap = reconcile(State(state.clone()), Path(h), headers.clone(), report())
            .await
            .unwrap()
            .0;
        assert_eq!(snap.workers.len(), 1);
        assert_eq!(snap.workers[0].user_id, owner);
        assert!(claim(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerClaim {
                generation: 7,
                auth_token: format!("ap_worker_{}", Uuid::new_v4().simple())
            })
        )
        .await
        .is_err());
        let token = claim(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerClaim {
                generation: 1,
                auth_token: format!("ap_worker_{}", Uuid::new_v4().simple()),
            }),
        )
        .await
        .unwrap()
        .0
        .auth_token;
        let duplicate = claim(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerClaim {
                generation: 1,
                auth_token: token.clone(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert!(duplicate.auth_token == token);
        assert!(claim(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerClaim {
                generation: 1,
                auth_token: format!("ap_worker_{}", Uuid::new_v4().simple())
            })
        )
        .await
        .is_err());
        assert_eq!(
            super::super::proxy_tokens::verify_worker(&mut conn, &token, id).unwrap(),
            owner
        );
        assert!(
            super::super::proxy_tokens::verify_worker(&mut conn, &token, Uuid::new_v4()).is_err()
        );
        assert!(
            crate::handlers::websocket::launcher_socket::load_desired_sessions(&mut conn, owner, h)
                .unwrap()
                .is_empty()
        );
        crate::db::session_lifecycle::pause(&mut conn, id).unwrap();
        assert!(super::super::proxy_tokens::verify_worker(&mut conn, &token, id).is_err());
        status(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerStatus {
                generation: 2,
                status: SharedWorkerPhase::Stopped,
                reason: None,
                exit_code: None,
            }),
        )
        .await
        .unwrap();
        let session = crate::schema::sessions::table
            .find(id)
            .first::<Session>(&mut conn)
            .unwrap();
        assert!(resume(&mut conn, &session, outsider).is_err());
        assert!(resume(&mut conn, &session, owner).unwrap());
        let snap = reconcile(State(state.clone()), Path(h), headers.clone(), report())
            .await
            .unwrap()
            .0;
        assert_eq!(snap.workers[0].generation, 3);
        assert!(snap.workers[0].resume);
        assert!(status(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerStatus {
                generation: 1,
                status: SharedWorkerPhase::Failed,
                reason: None,
                exit_code: Some(1)
            })
        )
        .await
        .is_err());
    }
}
