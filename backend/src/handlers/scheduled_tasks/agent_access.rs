use super::*;
use crate::{
    auth::BrowserUserId,
    schema::{schedule_session_grants as grants_table, sessions},
};
use axum::http::HeaderMap;
use shared::api::{AgentScheduleEdit, GrantedScheduledTask, ScheduleAccess, ScheduleSessionGrant};

fn owned_task(conn: &mut PgConnection, owner: Uuid, task: Uuid) -> Result<(), AppError> {
    scheduled_tasks::table
        .find(task)
        .filter(scheduled_tasks::user_id.eq(owner))
        .select(scheduled_tasks::id)
        .first::<Uuid>(conn)
        .optional()?
        .ok_or(AppError::NotFound("scheduled task"))?;
    Ok(())
}

pub async fn grants(
    State(state): State<Arc<AppState>>,
    BrowserUserId(owner): BrowserUserId,
    Path(task): Path<Uuid>,
) -> Result<Json<Vec<ScheduleSessionGrant>>, AppError> {
    state
        .with_db(move |conn| {
            owned_task(conn, owner, task)?;
            let rows = grants_table::table
                .filter(grants_table::task_id.eq(task))
                .select((grants_table::session_id, grants_table::can_edit))
                .load::<(Uuid, bool)>(conn)?;
            Ok(Json(
                rows.into_iter()
                    .map(|(session_id, edit)| ScheduleSessionGrant {
                        session_id,
                        access: if edit {
                            ScheduleAccess::Edit
                        } else {
                            ScheduleAccess::View
                        },
                    })
                    .collect(),
            ))
        })
        .await
}

pub async fn set_grant(
    State(state): State<Arc<AppState>>,
    BrowserUserId(owner): BrowserUserId,
    Path(task): Path<Uuid>,
    Json(grant): Json<ScheduleSessionGrant>,
) -> Result<axum::http::StatusCode, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                owned_task(conn, owner, task)?;
                sessions::table
                    .find(grant.session_id)
                    .filter(sessions::user_id.eq(owner))
                    .select(sessions::id)
                    .first::<Uuid>(conn)
                    .optional()?
                    .ok_or(AppError::NotFound("session"))?;
                if grant.access == ScheduleAccess::None {
                    diesel::delete(grants_table::table.find((task, grant.session_id)))
                        .execute(conn)?;
                } else {
                    let edit = grant.access == ScheduleAccess::Edit;
                    diesel::insert_into(grants_table::table)
                        .values((
                            grants_table::task_id.eq(task),
                            grants_table::session_id.eq(grant.session_id),
                            grants_table::can_edit.eq(edit),
                        ))
                        .on_conflict((grants_table::task_id, grants_table::session_id))
                        .do_update()
                        .set(grants_table::can_edit.eq(edit))
                        .execute(conn)?;
                }
                Ok(axum::http::StatusCode::NO_CONTENT)
            })
        })
        .await
}

pub(super) fn session_owner(
    state: &AppState,
    conn: &mut PgConnection,
    headers: &HeaderMap,
    session: Uuid,
) -> Result<Uuid, AppError> {
    let bearer = crate::auth::bearer_token(headers).ok_or(AppError::Unauthorized)?;
    let verified =
        crate::handlers::proxy_tokens::verify_and_get_user_with_token(state, conn, bearer)?;
    if verified.token.name != crate::handlers::proxy_tokens::LAUNCH_TOKEN_NAME
        || verified.token.session_id != Some(session)
    {
        return Err(AppError::Forbidden);
    }
    sessions::table
        .find(session)
        .filter(sessions::user_id.eq(verified.user_id))
        .select(sessions::user_id)
        .first(conn)
        .optional()?
        .ok_or(AppError::Forbidden)
}

/// Apply the owner's current secret rules to free-form fields before returning
/// schedule configuration to an agent, including on an otherwise unrelated edit.
fn agent_task_info(
    task: ScheduledTask,
    rules: &crate::secrets::redaction::Redactor,
) -> ScheduledTaskInfo {
    let mut info = task_to_info(task);
    let fields = &mut info.fields;
    for value in [
        &mut fields.name,
        &mut fields.prompt,
        &mut fields.cron_expression,
        &mut fields.timezone,
        &mut info.hostname,
        &mut fields.launch.working_directory,
    ] {
        *value = rules.redact_str(value);
    }
    for value in fields
        .launch
        .session_name
        .iter_mut()
        .chain(fields.launch.claude_args.iter_mut())
    {
        *value = rules.redact_str(value);
    }
    if let WorktreeMode::Repo {
        branch: Some(branch),
    }
    | WorktreeMode::Scratch {
        branch: Some(branch),
    } = &mut fields.launch.worktree
    {
        *branch = rules.redact_str(branch);
    }
    info
}

fn visible_tasks(
    conn: &mut PgConnection,
    owner: Uuid,
    session: Uuid,
    id: Option<Uuid>,
) -> Result<Vec<GrantedScheduledTask>, AppError> {
    let mut query = scheduled_tasks::table
        .inner_join(grants_table::table)
        .filter(scheduled_tasks::user_id.eq(owner))
        .filter(grants_table::session_id.eq(session))
        .order((scheduled_tasks::name.asc(), scheduled_tasks::id.asc()))
        .select((ScheduledTask::as_select(), grants_table::can_edit))
        .into_boxed();
    if let Some(id) = id {
        query = query.filter(scheduled_tasks::id.eq(id));
    }
    let tasks = query.load::<(ScheduledTask, bool)>(conn)?;
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
    Ok(tasks
        .into_iter()
        .map(|(task, edit)| GrantedScheduledTask {
            task: agent_task_info(task, &rules),
            access: if edit {
                ScheduleAccess::Edit
            } else {
                ScheduleAccess::View
            },
        })
        .collect())
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Vec<GrantedScheduledTask>>, AppError> {
    let auth = state.clone();
    state
        .with_db(move |conn| {
            let owner = session_owner(&auth, conn, &headers, session)?;
            visible_tasks(conn, owner, session, None).map(Json)
        })
        .await
}

pub async fn view(
    State(state): State<Arc<AppState>>,
    Path((session, task)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<GrantedScheduledTask>, AppError> {
    let auth = state.clone();
    state
        .with_db(move |conn| {
            let owner = session_owner(&auth, conn, &headers, session)?;
            visible_tasks(conn, owner, session, Some(task))?
                .pop()
                .map(Json)
                .ok_or(AppError::NotFound("scheduled task"))
        })
        .await
}

pub async fn edit(
    State(state): State<Arc<AppState>>,
    Path((session, task)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(patch): Json<AgentScheduleEdit>,
) -> Result<Json<ScheduledTaskInfo>, AppError> {
    let auth = state.clone();
    let (owner, updated) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let owner = session_owner(&auth, conn, &headers, session)?;
                let allowed = grants_table::table
                    .find((task, session))
                    .select(grants_table::can_edit)
                    .for_share()
                    .first::<bool>(conn)
                    .optional()?;
                if allowed != Some(true) {
                    return Err(AppError::Forbidden);
                }
                if patch == AgentScheduleEdit::default() {
                    return Err(AppError::BadRequest("Provide at least one schedule change"));
                }
                crate::secrets::redaction::lock_generation(conn)?;
                let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
                if [
                    &patch.name,
                    &patch.prompt,
                    &patch.timezone,
                    &patch.cron_expression,
                ]
                .into_iter()
                .flatten()
                .any(|text| rules.redact_str(text) != *text)
                {
                    return Err(AppError::BadRequest(
                        "Schedule change contains a protected value",
                    ));
                }
                if let Some(tz) = &patch.timezone {
                    if shared::timezone::canonicalize_timezone(tz)
                        .parse::<chrono_tz::Tz>()
                        .is_err()
                    {
                        return Err(AppError::BadRequest("Unrecognized time zone"));
                    }
                }
                let req = UpdateScheduledTaskRequest {
                    name: patch.name,
                    cron_expression: patch.cron_expression,
                    timezone: patch.timezone,
                    prompt: patch.prompt,
                    enabled: patch.enabled,
                    ..Default::default()
                };
                Ok((
                    owner,
                    agent_task_info(update_task(conn, owner, task, req)?, &rules),
                ))
            })
        })
        .await?;
    let sync = state.clone();
    state
        .db_pool
        .run_db_work(move || send_schedule_sync(&sync, owner))
        .await?;
    Ok(Json(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::proxy_tokens::{
        issue_proxy_token, link_token_to_session, TokenPersist, LAUNCH_TOKEN_NAME,
    };
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

    #[tokio::test]
    async fn only_current_task_grants_authorize_the_bound_session() {
        let Some(pool) = shared_pool() else { return };
        let state = Arc::new(test_app_state(pool.clone()));
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "schedule-access").id;
        let foreign = insert_user(&mut conn, "foreign-schedule-access").id;
        let session = insert_session(&mut conn, owner, "editor").id;
        let sibling = insert_session(&mut conn, owner, "sibling").id;
        let other = insert_session(&mut conn, foreign, "other").id;
        let add = |conn: &mut PgConnection, user| {
            diesel::insert_into(scheduled_tasks::table)
                .values((
                    scheduled_tasks::user_id.eq(user),
                    scheduled_tasks::name.eq("Morning checks"),
                    scheduled_tasks::cron_expression.eq("0 9 * * *"),
                    scheduled_tasks::hostname.eq("host"),
                    scheduled_tasks::working_directory.eq("/home/project"),
                    scheduled_tasks::prompt.eq("Run tests"),
                ))
                .returning(scheduled_tasks::id)
                .get_result::<Uuid>(conn)
                .unwrap()
        };
        let task = add(&mut conn, owner);
        let hidden = add(&mut conn, owner);
        let theirs = add(&mut conn, foreign);
        let token = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            owner,
            TokenPersist::Create {
                name: LAUNCH_TOKEN_NAME,
            },
            None,
        )
        .unwrap()
        .token;
        link_token_to_session(&mut conn, &token, session);
        drop(conn);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let grant = |sid, tid, access| {
            set_grant(
                State(state.clone()),
                BrowserUserId(owner),
                Path(tid),
                Json(ScheduleSessionGrant {
                    session_id: sid,
                    access,
                }),
            )
        };
        let changes = |tid| {
            edit(
                State(state.clone()),
                Path((session, tid)),
                headers.clone(),
                Json(AgentScheduleEdit {
                    enabled: Some(false),
                    ..Default::default()
                }),
            )
        };
        let listing = || list(State(state.clone()), Path(session), headers.clone());
        assert!(listing().await.unwrap().0.is_empty());
        assert!(
            list_tasks_handler(State(state.clone()), CurrentUserId(owner), headers.clone())
                .await
                .is_err()
        );
        assert!(delete_task_handler(
            State(state.clone()),
            CurrentUserId(owner),
            headers.clone(),
            Path(task)
        )
        .await
        .is_err());
        assert!(run_task_now(
            State(state.clone()),
            CurrentUserId(owner),
            headers.clone(),
            Path(task)
        )
        .await
        .is_err());
        assert!(upcoming_tasks_handler(
            State(state.clone()),
            CurrentUserId(owner),
            headers.clone()
        )
        .await
        .is_err());
        assert!(list_runs_handler(
            State(state.clone()),
            CurrentUserId(owner),
            headers.clone(),
            Path(task)
        )
        .await
        .is_err());
        assert!(grant(other, task, ScheduleAccess::Edit).await.is_err());
        assert!(grant(session, theirs, ScheduleAccess::Edit).await.is_err());
        use crate::handlers::scheduled_tasks::access_cards;
        let ask = |access| {
            access_cards::request(
                State(state.clone()),
                Path(session),
                headers.clone(),
                Json(access),
            )
        };
        let decide = |user, sid, id, task| {
            access_cards::decide(
                State(state.clone()),
                BrowserUserId(user),
                Path((sid, id)),
                Json(task),
            )
        };
        let id = ask(ScheduleAccess::View).await.unwrap().0;
        assert_eq!(ask(ScheduleAccess::View).await.unwrap().0, id);
        assert!(listing().await.unwrap().0.is_empty());
        assert!(decide(foreign, session, id, Some(task)).await.is_err());
        assert!(decide(owner, sibling, id, Some(task)).await.is_err());
        assert!(decide(owner, session, id, Some(theirs)).await.is_err());
        assert_eq!(
            decide(owner, session, id, None).await.unwrap().0.status,
            "Denied"
        );
        assert!(decide(owner, session, id, Some(task)).await.is_err());
        let id = ask(ScheduleAccess::View).await.unwrap().0;
        assert_eq!(
            decide(owner, session, id, Some(task))
                .await
                .unwrap()
                .0
                .status,
            "Approved"
        );
        let visible = listing().await.unwrap().0;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].task.id, task);
        assert_eq!(visible[0].access, ScheduleAccess::View);
        assert!(changes(task).await.is_err());
        assert!(view(
            State(state.clone()),
            Path((session, hidden)),
            headers.clone()
        )
        .await
        .is_err());
        assert!(list(State(state.clone()), Path(sibling), headers.clone())
            .await
            .is_err());
        let id = ask(ScheduleAccess::Edit).await.unwrap().0;
        assert!(changes(task).await.is_err());
        assert_eq!(
            decide(owner, session, id, Some(task))
                .await
                .unwrap()
                .0
                .status,
            "Approved"
        );
        assert!(!changes(task).await.unwrap().0.enabled);
        assert!(changes(hidden).await.is_err());
        grant(session, task, ScheduleAccess::View).await.unwrap();
        assert!(changes(task).await.is_err());
        grant(session, task, ScheduleAccess::None).await.unwrap();
        assert!(listing().await.unwrap().0.is_empty());
        assert!(changes(task).await.is_err());
    }
}
