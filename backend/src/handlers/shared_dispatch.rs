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
    if !matches!(
        req.launch.agent_type,
        shared::AgentType::Claude | shared::AgentType::Codex
    ) {
        return Err(AppError::BadRequest(
            "Shared computers support Claude and Codex sessions",
        ));
    }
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
    let name = shared::strings::trimmed_non_blank(
        req.name.as_deref().or(req.launch.session_name.as_deref()),
    )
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

pub(super) fn lock_host_for_session(conn: &mut PgConnection, session: Uuid) -> QueryResult<bool> {
    diesel::sql_query("SELECT h.id FROM shared_hosts h JOIN shared_host_sessions w ON h.id=w.host_id WHERE w.session_id=$1 FOR UPDATE OF h")
        .bind::<SqlUuid, _>(session).get_result::<Host>(conn).optional().map(|host|host.is_some())
}

/// Capture the connection being stopped while holding admission/dispatch locks.
/// A delayed notification cannot terminate a replacement worker.
pub(crate) fn pause_connected_shared_worker(
    conn: &mut PgConnection,
    manager: &crate::handlers::websocket::SessionManager,
    session: Uuid,
) -> QueryResult<bool> {
    let captured = conn.transaction::<_, diesel::result::Error, _>(|conn| {
        if !lock_host_for_session(conn, session)? {
            return Ok(None);
        }
        let generation = manager.current_connection_gen(&session);
        crate::db::session_lifecycle::pause(conn, session)?;
        Ok(Some(generation))
    })?;
    if let Some(Some(generation)) = captured {
        manager.terminate_shared_proxy(session, generation);
    }
    Ok(captured.is_some())
}

pub(crate) fn stop(conn: &mut PgConnection, session: Uuid) -> QueryResult<usize> {
    use crate::schema::{proxy_auth_tokens as tokens, shared_host_sessions as workers};
    // Stop, resume, and claim serialize on the same host, assignment, session,
    // then credential. Personal sessions take no row locks on this query.
    if !lock_host_for_session(conn, session)? {
        return Ok(0);
    }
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
    use crate::schema::sessions;
    sessions::table
        .find(session)
        .select(sessions::id)
        .for_update()
        .first::<Uuid>(conn)?;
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
        let (active, phase, deleting) = workers::table
            .find(session.id)
            .select((
                workers::desired_running,
                workers::phase,
                workers::delete_record_costs,
            ))
            .for_update()
            .first::<(bool, String, Option<bool>)>(conn)?;
        if deleting.is_some() {
            return Err(AppError::Conflict("Shared session is closing"));
        }
        if phase == "stopping" {
            return Err(AppError::Conflict("The previous worker is still stopping"));
        }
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
// A session that has never been sent input has no native conversation to
// resume: Claude writes its transcript and Codex its rollout only on the first
// turn, so resuming one fails with "no rollout found". Start it fresh under the
// same Portal session instead, as the personal launcher does
// (`reconcile_resume_flag`). Any input at all keeps `resume`, so a conversation
// that may hold history is never replaced; the launcher also upgrades a fresh
// Claude start to a resume if a transcript exists.
const WORKERS:&str="SELECT w.session_id,w.generation,w.desired_running,(w.resume AND s.input_seq>0) AS resume,w.token_id,s.user_id,s.agent_type,s.session_name FROM shared_host_sessions w JOIN sessions s ON s.id=w.session_id WHERE w.host_id=$1";

pub async fn reconcile(
    State(state): State<Arc<AppState>>,
    Path(host): Path<Uuid>,
    headers: HeaderMap,
    Json(report): Json<SharedWorkerReconcile>,
) -> Result<Json<SharedWorkerSnapshot>, AppError> {
    let manager = state.session_manager.clone();
    let (snapshot, stopped) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                super::shared_hosts::authenticate_controller(conn, host, &headers)?;
                let machine = super::shared_hosts::record_machine_heartbeat(
                    conn,
                    host,
                    &report.controller_version,
                    report.running,
                )?;
                let mut stopped =
                    super::shared_host_deletion::fence_disabled(conn, &manager, host)?;
                stopped.extend(super::shared_dispatch_schedules::reconcile(
                    conn, host, &manager,
                )?);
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
                    Json(SharedWorkerSnapshot {
                        draining: machine.draining,
                        max_sessions: machine.max_sessions,
                        restart_generation: machine.restart_generation,
                        workers,
                    }),
                    stopped,
                ))
            })
        })
        .await?;
    for (id, generation) in stopped {
        state.session_manager.terminate_shared_proxy(id, generation);
    }
    if let Err(error) = super::shared_host_deletion::finish_ready(&state, host).await {
        tracing::warn!(?error, %host, "{}: shared host deferred deletion will retry", crate::markers::SHARED_HOST_DELETE_FAILED);
    }
    Ok(snapshot)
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

type WorkerClaimResponse = (
    [(axum::http::HeaderName, &'static str); 1],
    Json<SharedWorkerCredential>,
);

pub async fn claim(
    State(state): State<Arc<AppState>>,
    Path((host, session)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(req): Json<SharedWorkerClaim>,
) -> Result<WorkerClaimResponse, AppError> {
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
                use crate::schema::sessions;
                sessions::table
                    .find(session)
                    .select(sessions::id)
                    .for_update()
                    .first::<Uuid>(conn)?;
                if let Some(prior) = w.token_id {
                    t::table
                        .find(prior)
                        .filter(t::session_id.eq(session))
                        .filter(t::token_hash.eq(crate::jwt::hash_token(&req.auth_token)))
                        .filter(
                            t::expires_at
                                .is_null()
                                .or(t::expires_at.gt(chrono::Utc::now().naive_utc())),
                        )
                        .filter(t::revoked.eq(false))
                        .select(t::id)
                        .first::<Uuid>(conn)
                        .optional()?
                        .ok_or(AppError::Conflict(
                            "This worker generation already has a different or expired credential",
                        ))?;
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
                }
                Ok((
                    [(axum::http::header::CACHE_CONTROL, "no-store")],
                    Json(SharedWorkerCredential {
                        auth_token: req.auth_token,
                    }),
                ))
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
    let app = state.clone();
    let stopped = state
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
                let mut stopped = None;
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
                    stopped = app.session_manager.current_connection_gen(&session);
                    crate::db::session_lifecycle::pause(conn, session)?;
                }
                // Persist only a bounded operational category; provider output can contain credentials.
                let reason=matches!(req.status,SharedWorkerPhase::Failed).then(||match req.reason.as_deref() {
                    Some("OOMKilled")=>"Memory limit exceeded",
                    Some("ImagePullBackOff"|"ErrImagePull"|"ErrImageNeverPull"|"InvalidImageName")=>"Could not pull worker image",
                    Some("Unschedulable"|"FailedScheduling")=>"No capacity to schedule pod",
                    Some("CreateContainerConfigError"|"CreateContainerError")=>"Worker configuration failed",
                    Some("start_failed")=>"Worker could not be started",
                    Some("credential_lost")=>"Worker credential was lost; start the session again",
                    Some("unsupported_agent")=>"This agent cannot run on a shared computer",
                    _=>"Worker process failed",
                });
                diesel::sql_query("UPDATE shared_host_sessions SET phase=$2,failure_reason=$3 WHERE session_id=$1")
                    .bind::<SqlUuid,_>(session).bind::<Text,_>(phase).bind::<Nullable<Text>,_>(reason).execute(conn)?;
                Ok(stopped)
            })
        })
        .await?;
    if let Some(generation) = stopped {
        state
            .session_manager
            .terminate_shared_proxy(session, generation);
    }
    Ok(super::responses::EmptyResponse::NO_CONTENT)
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
        diesel::sql_query("INSERT INTO shared_hosts (owner_user_id,name,max_sessions,machine_token_hash,last_seen_at) VALUES ($1,'Test workspace',1,$2,now()) RETURNING id")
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
        for agent in [shared::AgentType::Muse, shared::AgentType::Antigravity] {
            let mut unsupported = req.clone();
            unsupported.launch.agent_type = agent;
            assert!(matches!(
                enqueue(&mut conn, owner, h, &unsupported),
                Err(AppError::BadRequest(_))
            ));
        }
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
        let (cache_headers, Json(credential)) = claim(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerClaim {
                generation: 1,
                auth_token: format!("ap_worker_{}", Uuid::new_v4().simple()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(cache_headers[0].1, "no-store");
        let token = credential.auth_token;
        let (_, Json(duplicate)) = claim(
            State(state.clone()),
            Path((h, id)),
            headers.clone(),
            Json(SharedWorkerClaim {
                generation: 1,
                auth_token: token.clone(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(duplicate.auth_token, token);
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
        // Race a resume of the active session with a stop. Neither ordering can
        // reauthorize the claimed worker before its stop acknowledgement.
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            let stop = threads.spawn(|| {
                let mut db = pool.get().unwrap();
                ready.wait();
                crate::db::session_lifecycle::pause(&mut db, id).unwrap();
            });
            let active_session = crate::schema::sessions::table
                .find(id)
                .first::<Session>(&mut conn)
                .unwrap();
            ready.wait();
            assert!(matches!(
                resume(&mut conn, &active_session, owner),
                Ok(true) | Err(AppError::Conflict(_))
            ));
            stop.join().unwrap();
        });
        assert!(super::super::proxy_tokens::verify_worker(&mut conn, &token, id).is_err());
        let stopped_session = crate::schema::sessions::table
            .find(id)
            .first::<Session>(&mut conn)
            .unwrap();
        assert!(matches!(
            resume(&mut conn, &stopped_session, owner),
            Err(AppError::Conflict(_))
        ));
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
        // Never sent input: nothing native to resume, so it starts fresh.
        assert!(!snap.workers[0].resume);
        diesel::update(crate::schema::sessions::table.find(id))
            .set(crate::schema::sessions::input_seq.eq(1_i64))
            .execute(&mut conn)
            .unwrap();
        let snap = reconcile(State(state.clone()), Path(h), headers.clone(), report())
            .await
            .unwrap()
            .0;
        assert_eq!(snap.workers[0].generation, 3);
        assert!(snap.workers[0].resume);
        assert!(matches!(
            claim(
                State(state.clone()),
                Path((h, id)),
                headers.clone(),
                Json(SharedWorkerClaim {
                    generation: 3,
                    auth_token: token
                })
            )
            .await,
            Err(AppError::Conflict(_))
        ));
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
    #[tokio::test]
    async fn timed_out_schedule_only_terminates_the_generation_seen_before_commit() {
        use crate::handlers::websocket::conn_channel;
        use crate::schema::{scheduled_task_runs, scheduled_tasks};
        use tokio_util::sync::CancellationToken;
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool.clone());
        let mut conn = pool.get().unwrap();
        let user = insert_user(&mut conn, "timed-workspace").id;
        let h = host(&mut conn, user, &Uuid::new_v4().to_string());
        let session = enqueue(&mut conn, user, h, &request(h)).unwrap().session_id;
        let task = diesel::insert_into(scheduled_tasks::table)
            .values((
                scheduled_tasks::user_id.eq(user),
                scheduled_tasks::name.eq("Timeout"),
                scheduled_tasks::cron_expression.eq("* * * * *"),
                scheduled_tasks::hostname.eq(format!("shared/{h}")),
                scheduled_tasks::working_directory.eq("/workspace"),
                scheduled_tasks::prompt.eq("check"),
                scheduled_tasks::max_runtime_minutes.eq(1),
            ))
            .returning(scheduled_tasks::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap();
        let start = chrono::Utc::now().naive_utc() - chrono::Duration::minutes(2);
        let run = diesel::insert_into(scheduled_task_runs::table)
            .values((
                scheduled_task_runs::task_id.eq(task),
                scheduled_task_runs::user_id.eq(user),
                scheduled_task_runs::session_id.eq(session),
                scheduled_task_runs::started_at.eq(start),
            ))
            .returning(scheduled_task_runs::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap();
        let manager = &state.session_manager;
        let (tx, _rx) = conn_channel(8);
        let old = manager.register_session(session.into(), tx, CancellationToken::new());
        let stopped = conn
            .transaction::<_, diesel::result::Error, _>(|conn| {
                assert!(lock_host_for_session(conn, session)?);
                super::super::shared_dispatch_schedules::reconcile(conn, h, manager)
            })
            .unwrap();
        assert_eq!(stopped, vec![(session, old)]);
        assert_eq!(
            scheduled_task_runs::table
                .find(run)
                .select(scheduled_task_runs::outcome)
                .first::<Option<String>>(&mut conn)
                .unwrap()
                .as_deref(),
            Some(shared::api::ScheduledRunOutcome::TimedOut.as_str())
        );
        let (next_tx, mut next_rx) = conn_channel(8);
        manager.register_session(session.into(), next_tx, CancellationToken::new());
        for (id, generation) in stopped {
            manager.terminate_shared_proxy(id, generation);
        }
        assert!(
            next_rx.try_recv().is_err(),
            "a delayed timeout cannot terminate the replacement"
        );
    }
}
