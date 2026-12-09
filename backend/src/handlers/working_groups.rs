//! Working groups: a lead session that tasks a set of worker sessions.
//!
//! Adding a session to a group writes a lane row and nothing else: the
//! session is not restarted, messaged or re-prompted. The one exception is
//! opt-in: creating a group with `brief_lead` sends the lead a first message
//! with the goal and its workers. A group and its lanes belong to one user,
//! and only sessions that user owns can be placed in it.

use axum::{
    extract::{Path, State},
    Json,
};
use chrono::NaiveDateTime;
use diesel::prelude::*;
use shared::api::{
    normalize_status_line, validate_lanes, validate_summarizer_model, CreateWorkingGroupRequest,
    GroupLane, LaneAssignment, LaneRole, UpdateWorkingGroupRequest, WorkingGroupInfo,
    WorkingGroupListResponse, MAX_GROUP_GOAL_LEN, MAX_GROUP_NAME_LEN,
};
use std::sync::Arc;
use uuid::Uuid;

use crate::{
    auth::CurrentUserId,
    errors::AppError,
    handlers::responses::EmptyResponse,
    schema::{sessions, working_group_lanes as lanes, working_groups as groups},
    AppState,
};

/// `GET /api/groups`: the caller's groups, oldest first.
pub async fn list_groups(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
) -> Result<Json<WorkingGroupListResponse>, AppError> {
    let mut conn = app_state.conn()?;
    Ok(Json(WorkingGroupListResponse {
        groups: load_groups(&mut conn, user_id, None)?,
    }))
}

/// `POST /api/groups`.
pub async fn create_group(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    Json(req): Json<CreateWorkingGroupRequest>,
) -> Result<Json<WorkingGroupInfo>, AppError> {
    let name = validate_name(&req.name)?;
    let goal = validate_goal(req.goal.as_deref())?;
    let summarizer_model = req
        .summarizer_model
        .as_deref()
        .map(validate_summarizer_model)
        .transpose()
        .map_err(AppError::BadRequest)?
        .flatten();
    validate_lanes(&req.lanes).map_err(AppError::BadRequest)?;
    let mut conn = app_state.conn()?;
    let group_id = conn.transaction::<_, AppError, _>(|conn| {
        let id: Uuid = diesel::insert_into(groups::table)
            .values((
                groups::owner_id.eq(user_id),
                groups::name.eq(name),
                groups::goal.eq(goal),
                groups::summarizer_model.eq(summarizer_model),
            ))
            .returning(groups::id)
            .get_result(conn)?;
        replace_lanes(conn, user_id, id, &req.lanes)?;
        Ok(id)
    })?;
    let group = load_group(&mut conn, user_id, group_id)?;
    if req.brief_lead {
        if let Some(lead) = group.lead() {
            let brief = lead_brief(&mut conn, &group)?;
            app_state.session_manager.set_last_input_sender(
                lead.session_id,
                user_id,
                "Working group".to_string(),
            );
            app_state.session_manager.enqueue_input(
                &app_state.db_pool,
                &lead.session_id.to_string(),
                lead.session_id,
                crate::handlers::websocket::EnqueueInput {
                    content: serde_json::Value::String(brief),
                    send_mode: None,
                    reasoning_effort: None,
                    client_msg_id: None,
                },
            );
        }
    }
    app_state
        .session_manager
        .broadcast_to_user(&user_id, shared::ServerToClient::WorkingGroupsChanged);
    Ok(Json(group))
}

/// The lead's first message: the goal, its workers, and how to task them
/// with the existing agent-to-agent commands.
fn lead_brief(conn: &mut PgConnection, group: &WorkingGroupInfo) -> Result<String, AppError> {
    let worker_ids: Vec<Uuid> = group
        .lanes
        .iter()
        .filter(|lane| lane.role == LaneRole::Worker)
        .map(|lane| lane.session_id)
        .collect();
    let names: Vec<(Uuid, String)> = sessions::table
        .filter(sessions::id.eq_any(&worker_ids))
        .select((sessions::id, sessions::session_name))
        .load(conn)?;
    let mut brief = format!(
        "You are the lead of the working group \"{}\" in Agent Portal. The user \
         talks to you here; the other sessions in the group are your workers.\n",
        group.name
    );
    if let Some(goal) = &group.goal {
        brief.push_str(&format!("\nGoal:\n{goal}\n"));
    }
    if worker_ids.is_empty() {
        brief.push_str(
            "\nThe group has no workers yet. Ask the user to add sessions to it, \
             or work on the goal directly.\n",
        );
    } else {
        brief.push_str("\nWorkers:\n");
        for id in &worker_ids {
            let name = names
                .iter()
                .find(|(sid, _)| sid == id)
                .map_or("unnamed", |(_, name)| name.as_str());
            brief.push_str(&format!("- {name} ({id})\n"));
        }
        brief.push_str(
            "\nBreak the goal into tasks and keep each worker busy. Task a worker \
             with `agent-portal message send <session-id> \"...\"`, and check on \
             one without interrupting it with `agent-portal message peek \
             <session-id>`. Their replies arrive here as agent messages. Keep \
             the user informed with short progress reports in this conversation.\n",
        );
    }
    brief.push_str("\nStart by planning the work, then hand out the first tasks.");
    Ok(brief)
}

/// `PATCH /api/groups/{id}`.
pub async fn update_group(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    Path(group_id): Path<Uuid>,
    Json(req): Json<UpdateWorkingGroupRequest>,
) -> Result<Json<WorkingGroupInfo>, AppError> {
    let name = req.name.as_deref().map(validate_name).transpose()?;
    let goal = req
        .goal
        .as_deref()
        .map(|g| validate_goal(Some(g)))
        .transpose()?;
    if let Some(lanes) = &req.lanes {
        validate_lanes(lanes).map_err(AppError::BadRequest)?;
    }
    let summarizer_model = req
        .summarizer_model
        .as_deref()
        .map(validate_summarizer_model)
        .transpose()
        .map_err(AppError::BadRequest)?;
    let mut conn = app_state.conn()?;
    conn.transaction::<_, AppError, _>(|conn| {
        let owned = groups::table
            .filter(groups::id.eq(group_id))
            .filter(groups::owner_id.eq(user_id))
            .select(groups::id)
            .for_update()
            .first::<Uuid>(conn)
            .optional()?;
        if owned.is_none() {
            return Err(AppError::NotFound("working group"));
        }
        let target = groups::table.find(group_id);
        if let Some(name) = name {
            diesel::update(target)
                .set(groups::name.eq(name))
                .execute(conn)?;
        }
        if let Some(goal) = goal {
            diesel::update(target)
                .set(groups::goal.eq(goal))
                .execute(conn)?;
        }
        if let Some(model) = summarizer_model {
            diesel::update(target)
                .set(groups::summarizer_model.eq(model))
                .execute(conn)?;
        }
        if let Some(lanes) = &req.lanes {
            replace_lanes(conn, user_id, group_id, lanes)?;
        }
        diesel::update(target)
            .set(groups::updated_at.eq(diesel::dsl::now))
            .execute(conn)?;
        Ok(())
    })?;
    let group = load_group(&mut conn, user_id, group_id)?;
    app_state
        .session_manager
        .broadcast_to_user(&user_id, shared::ServerToClient::WorkingGroupsChanged);
    Ok(Json(group))
}

/// `DELETE /api/groups/{id}`. The sessions are untouched.
pub async fn delete_group(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    Path(group_id): Path<Uuid>,
) -> Result<EmptyResponse, AppError> {
    let mut conn = app_state.conn()?;
    let deleted = diesel::delete(
        groups::table
            .filter(groups::id.eq(group_id))
            .filter(groups::owner_id.eq(user_id)),
    )
    .execute(&mut conn)?;
    if deleted == 0 {
        return Err(AppError::NotFound("working group"));
    }
    app_state
        .session_manager
        .broadcast_to_user(&user_id, shared::ServerToClient::WorkingGroupsChanged);
    Ok(EmptyResponse::NO_CONTENT)
}

/// Set or clear the status line of the lane `session_id` fills, and return
/// the group's owner to notify. The line is redacted before it is stored.
pub fn set_status_line(
    conn: &mut PgConnection,
    session_id: Uuid,
    line: Option<&str>,
) -> Result<Uuid, AppError> {
    conn.transaction(|conn| {
        let owner = lanes::table
            .inner_join(groups::table)
            .filter(lanes::session_id.eq(session_id))
            .select(groups::owner_id)
            .first::<Uuid>(conn)
            .optional()?
            .ok_or(AppError::NotFound("this session is not in a working group"))?;
        crate::secrets::redaction::lock_generation(conn)?;
        let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
        let line = line
            .and_then(normalize_status_line)
            .and_then(|line| normalize_status_line(&rules.redact_str(&line)));
        diesel::update(lanes::table.filter(lanes::session_id.eq(session_id)))
            .set((
                lanes::status_line.eq(line),
                lanes::status_updated_at.eq(diesel::dsl::now),
            ))
            .execute(conn)?;
        Ok(owner)
    })
}

fn validate_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest("group name must not be blank"));
    }
    if name.chars().count() > MAX_GROUP_NAME_LEN {
        return Err(AppError::BadRequest("group name is too long"));
    }
    Ok(name.to_string())
}

fn validate_goal(goal: Option<&str>) -> Result<Option<String>, AppError> {
    let goal = goal.map(str::trim).filter(|g| !g.is_empty());
    if goal.is_some_and(|g| g.chars().count() > MAX_GROUP_GOAL_LEN) {
        return Err(AppError::BadRequest("group goal is too long"));
    }
    Ok(goal.map(str::to_string))
}

/// Make `assigned` the group's lanes, in order. Every session must belong to
/// `user_id`. A session already in another of the user's groups moves here;
/// a session that stays in this group keeps its status line.
fn replace_lanes(
    conn: &mut PgConnection,
    user_id: Uuid,
    group_id: Uuid,
    assigned: &[LaneAssignment],
) -> Result<(), AppError> {
    let ids: Vec<Uuid> = assigned.iter().map(|l| l.session_id).collect();
    let owned: i64 = sessions::table
        .filter(sessions::id.eq_any(&ids))
        .filter(sessions::user_id.eq(user_id))
        .count()
        .get_result(conn)?;
    if owned != ids.len() as i64 {
        return Err(AppError::BadRequest(
            "a group can only hold sessions you own",
        ));
    }
    diesel::delete(
        lanes::table
            .filter(lanes::group_id.eq(group_id))
            .filter(lanes::session_id.ne_all(&ids)),
    )
    .execute(conn)?;
    // Demote first so the one-lead index never sees two leads mid-update.
    diesel::update(lanes::table.filter(lanes::group_id.eq(group_id)))
        .set(lanes::role.eq(LaneRole::Worker.as_str()))
        .execute(conn)?;
    for (position, lane) in assigned.iter().enumerate() {
        let moved_from_elsewhere = lanes::table
            .filter(lanes::session_id.eq(lane.session_id))
            .filter(lanes::group_id.ne(group_id))
            .select(lanes::id)
            .first::<Uuid>(conn)
            .optional()?;
        if moved_from_elsewhere.is_some() {
            diesel::delete(lanes::table.filter(lanes::session_id.eq(lane.session_id)))
                .execute(conn)?;
        }
        diesel::insert_into(lanes::table)
            .values((
                lanes::group_id.eq(group_id),
                lanes::session_id.eq(lane.session_id),
                lanes::role.eq(lane.role.as_str()),
                lanes::position.eq(position as i32),
            ))
            .on_conflict(lanes::session_id)
            .do_update()
            .set((
                lanes::role.eq(lane.role.as_str()),
                lanes::position.eq(position as i32),
            ))
            .execute(conn)?;
    }
    Ok(())
}

#[derive(Queryable)]
struct LaneRow {
    group_id: Uuid,
    session_id: Uuid,
    role: String,
    status_line: Option<String>,
    status_updated_at: Option<NaiveDateTime>,
    summary: Option<String>,
    summary_updated_at: Option<NaiveDateTime>,
}

fn iso(at: Option<NaiveDateTime>) -> Option<String> {
    at.map(|t| t.and_utc().to_rfc3339())
}

/// The user's groups (or just `only`), with lanes in display order.
fn load_groups(
    conn: &mut PgConnection,
    user_id: Uuid,
    only: Option<Uuid>,
) -> Result<Vec<WorkingGroupInfo>, AppError> {
    let mut query = groups::table
        .filter(groups::owner_id.eq(user_id))
        .order((groups::created_at.asc(), groups::id.asc()))
        .select((
            groups::id,
            groups::name,
            groups::goal,
            groups::summarizer_model,
        ))
        .into_boxed();
    if let Some(id) = only {
        query = query.filter(groups::id.eq(id));
    }
    let rows: Vec<(Uuid, String, Option<String>, Option<String>)> = query.load(conn)?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let lane_rows: Vec<LaneRow> = lanes::table
        .filter(lanes::group_id.eq_any(&ids))
        .order((lanes::group_id, lanes::position.asc()))
        .select((
            lanes::group_id,
            lanes::session_id,
            lanes::role,
            lanes::status_line,
            lanes::status_updated_at,
            lanes::summary,
            lanes::summary_updated_at,
        ))
        .load(conn)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, goal, summarizer_model)| WorkingGroupInfo {
            id,
            name,
            goal,
            summarizer_model,
            lanes: lane_rows
                .iter()
                .filter(|lane| lane.group_id == id)
                .map(|lane| GroupLane {
                    session_id: lane.session_id,
                    role: lane.role.parse().unwrap_or(LaneRole::Worker),
                    status_line: lane.status_line.clone(),
                    status_updated_at: iso(lane.status_updated_at),
                    summary: lane.summary.clone(),
                    summary_updated_at: iso(lane.summary_updated_at),
                })
                .collect(),
        })
        .collect())
}

fn load_group(
    conn: &mut PgConnection,
    user_id: Uuid,
    group_id: Uuid,
) -> Result<WorkingGroupInfo, AppError> {
    load_groups(conn, user_id, Some(group_id))?
        .pop()
        .ok_or(AppError::NotFound("working group"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{insert_session, insert_user, shared_pool};

    fn lane(session_id: Uuid, role: LaneRole) -> LaneAssignment {
        LaneAssignment { session_id, role }
    }

    fn new_group(conn: &mut PgConnection, owner: Uuid, name: &str) -> Uuid {
        diesel::insert_into(groups::table)
            .values((groups::owner_id.eq(owner), groups::name.eq(name)))
            .returning(groups::id)
            .get_result(conn)
            .unwrap()
    }

    #[test]
    fn the_lead_brief_names_the_goal_and_every_worker() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let user = insert_user(&mut conn, "groups");
        let (lead, w1, w2) = (
            insert_session(&mut conn, user.id, "planner"),
            insert_session(&mut conn, user.id, "backend-worker"),
            insert_session(&mut conn, user.id, "frontend-worker"),
        );
        let group = new_group(&mut conn, user.id, "Auth rewrite");
        diesel::update(groups::table.find(group))
            .set((
                groups::goal.eq("Move login to identities"),
                groups::summarizer_model.eq("haiku"),
            ))
            .execute(&mut conn)
            .unwrap();
        replace_lanes(
            &mut conn,
            user.id,
            group,
            &[
                lane(lead.id, LaneRole::Lead),
                lane(w1.id, LaneRole::Worker),
                lane(w2.id, LaneRole::Worker),
            ],
        )
        .unwrap();
        let info = load_group(&mut conn, user.id, group).unwrap();
        assert_eq!(info.summarizer_model.as_deref(), Some("haiku"));
        assert_eq!(info.lead().map(|l| l.session_id), Some(lead.id));

        let brief = lead_brief(&mut conn, &info).unwrap();
        assert!(brief.contains("\"Auth rewrite\""));
        assert!(brief.contains("Move login to identities"));
        assert!(brief.contains(&format!("- backend-worker ({})", w1.id)));
        assert!(brief.contains(&format!("- frontend-worker ({})", w2.id)));
        assert!(!brief.contains(&lead.id.to_string()));
        assert!(brief.contains("agent-portal message send"));
    }

    #[test]
    fn lanes_follow_the_requested_order_and_keep_status_across_updates() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let user = insert_user(&mut conn, "groups");
        let (a, b, c) = (
            insert_session(&mut conn, user.id, "a"),
            insert_session(&mut conn, user.id, "b"),
            insert_session(&mut conn, user.id, "c"),
        );
        let group = new_group(&mut conn, user.id, "g");
        replace_lanes(
            &mut conn,
            user.id,
            group,
            &[lane(a.id, LaneRole::Lead), lane(b.id, LaneRole::Worker)],
        )
        .unwrap();
        set_status_line(&mut conn, b.id, Some("working on it")).unwrap();

        // Swap the lead, add c, keep b.
        replace_lanes(
            &mut conn,
            user.id,
            group,
            &[
                lane(b.id, LaneRole::Lead),
                lane(c.id, LaneRole::Worker),
                lane(a.id, LaneRole::Worker),
            ],
        )
        .unwrap();
        let info = load_group(&mut conn, user.id, group).unwrap();
        let order: Vec<_> = info.lanes.iter().map(|l| (l.session_id, l.role)).collect();
        assert_eq!(
            order,
            vec![
                (b.id, LaneRole::Lead),
                (c.id, LaneRole::Worker),
                (a.id, LaneRole::Worker)
            ]
        );
        assert_eq!(info.lanes[0].status_line.as_deref(), Some("working on it"));
    }

    #[test]
    fn a_session_moves_between_groups_and_foreign_sessions_are_refused() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let user = insert_user(&mut conn, "groups");
        let other = insert_user(&mut conn, "groups-other");
        let mine = insert_session(&mut conn, user.id, "mine");
        let theirs = insert_session(&mut conn, other.id, "theirs");
        let first = new_group(&mut conn, user.id, "first");
        let second = new_group(&mut conn, user.id, "second");

        replace_lanes(
            &mut conn,
            user.id,
            first,
            &[lane(mine.id, LaneRole::Worker)],
        )
        .unwrap();
        replace_lanes(&mut conn, user.id, second, &[lane(mine.id, LaneRole::Lead)]).unwrap();
        assert!(load_group(&mut conn, user.id, first)
            .unwrap()
            .lanes
            .is_empty());
        assert_eq!(
            load_group(&mut conn, user.id, second).unwrap().lanes.len(),
            1
        );

        assert!(matches!(
            replace_lanes(
                &mut conn,
                user.id,
                first,
                &[lane(theirs.id, LaneRole::Worker)]
            ),
            Err(AppError::BadRequest(_))
        ));
        assert!(load_groups(&mut conn, other.id, None).unwrap().is_empty());
    }

    #[test]
    fn status_lines_need_a_lane_and_are_normalized() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        let user = insert_user(&mut conn, "groups");
        let session = insert_session(&mut conn, user.id, "s");
        assert!(matches!(
            set_status_line(&mut conn, session.id, Some("hi")),
            Err(AppError::NotFound(_))
        ));
        let group = new_group(&mut conn, user.id, "g");
        replace_lanes(
            &mut conn,
            user.id,
            group,
            &[lane(session.id, LaneRole::Worker)],
        )
        .unwrap();
        assert_eq!(
            set_status_line(&mut conn, session.id, Some("  first line\nsecond")).unwrap(),
            user.id
        );
        let info = load_group(&mut conn, user.id, group).unwrap();
        assert_eq!(info.lanes[0].status_line.as_deref(), Some("first line"));
        set_status_line(&mut conn, session.id, None).unwrap();
        let info = load_group(&mut conn, user.id, group).unwrap();
        assert_eq!(info.lanes[0].status_line, None);
    }
}
