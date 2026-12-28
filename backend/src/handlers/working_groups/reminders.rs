//! Notify both sides of a move. The edited group and any group it takes a
//! session from are the complete set whose membership can change.

use super::*;
use crate::handlers::websocket::{run_blocking, EnqueueInput};
use crate::schema::users;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

// Keep one owner's live group notices in commit order without retaining a
// mutex per historical account. A stripe collision only serializes edits.
static EDIT_LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

pub(super) fn change_group(
    state: &AppState,
    owner: Uuid,
    id: Uuid,
    assigned: &[LaneAssignment],
    brief_lead: bool,
    change: impl FnOnce(&mut PgConnection) -> Result<(), AppError>,
) -> Result<Option<WorkingGroupInfo>, AppError> {
    edit_roster(
        state,
        owner,
        assigned,
        brief_lead,
        |_| Ok(Some(id)),
        |conn, _| change(conn),
    )
}

/// Resolve membership under the same owner lock as group edits, so a fork
/// cannot inherit a stale roster or race another fork for the last slot.
pub(crate) fn create_group_aware_fork(
    state: &AppState,
    source: Uuid,
    draft: crate::db::session_lifecycle::DesiredSessionDraft,
    fork_notice: String,
) -> Result<(), AppError> {
    let owner = draft.user_id;
    let child = draft.session_id;
    edit_roster(
        state,
        owner,
        &[],
        false,
        |conn| {
            Ok(lanes::table
                .inner_join(groups::table)
                .filter(groups::owner_id.eq(owner))
                .filter(lanes::session_id.eq(source))
                .select(lanes::group_id)
                .first(conn)
                .optional()?)
        },
        |conn, group| {
            crate::db::session_lifecycle::create_desired_session(conn, draft)?;
            if let Some(group) = group {
                append_worker(conn, group, child)?;
            }
            // The new child has no connection yet. Its initial prompt replays
            // from Postgres along with any roster reminder after registration.
            state.session_manager.store_input(
                conn,
                child,
                EnqueueInput {
                    content: serde_json::Value::String(match group {
                        Some(g) => format!(
                            "Your role in working group \"{}\" is worker.\n{fork_notice}",
                            g.name
                        ),
                        None => fork_notice,
                    }),
                    send_mode: None,
                    reasoning_effort: None,
                    client_msg_id: None,
                },
                None,
            )?;
            Ok(())
        },
    )?;
    Ok(())
}

fn append_worker(
    conn: &mut PgConnection,
    group: &WorkingGroupInfo,
    child: Uuid,
) -> Result<(), AppError> {
    if group.lanes.len() >= shared::api::MAX_GROUP_LANES {
        return Err(AppError::Conflict(
            "Working group is full; remove a worker before adding a session",
        ));
    }
    let last = lanes::table
        .filter(lanes::group_id.eq(group.id))
        .select(diesel::dsl::max(lanes::position))
        .first::<Option<i32>>(conn)?;
    diesel::insert_into(lanes::table)
        .values((
            lanes::group_id.eq(group.id),
            lanes::session_id.eq(child),
            lanes::role.eq(LaneRole::Worker.as_str()),
            lanes::position.eq(last.unwrap_or(-1) + 1),
        ))
        .execute(conn)?;
    diesel::update(groups::table.find(group.id))
        .set(groups::updated_at.eq(diesel::dsl::now))
        .execute(conn)?;
    Ok(())
}

/// Create the session, its initial input, worker lane and roster reminders
/// atomically, using the same owner lock as interactive roster changes.
pub(crate) fn spawn_group_worker(
    state: &AppState,
    owner: Uuid,
    target: &str,
    child: Uuid,
    create: impl FnOnce(&mut PgConnection) -> Result<(), AppError>,
) -> Result<(), AppError> {
    edit_roster(
        state,
        owner,
        &[],
        false,
        |conn| {
            let owned = groups::table.filter(groups::owner_id.eq(owner));
            let id = if let Ok(id) = target.parse::<Uuid>() {
                owned
                    .filter(groups::id.eq(id))
                    .select(groups::id)
                    .first(conn)
                    .optional()?
            } else {
                let ids = owned
                    .filter(groups::name.eq(target))
                    .select(groups::id)
                    .limit(2)
                    .load::<Uuid>(conn)?;
                match ids.as_slice() {
                    [] => None,
                    [id] => Some(*id),
                    _ => {
                        return Err(AppError::BadRequest(
                            "Group name is ambiguous; use its UUID",
                        ))
                    }
                }
            };
            Ok(Some(id.ok_or(AppError::NotFound("working group"))?))
        },
        |conn, group| {
            create(conn)?;
            append_worker(
                conn,
                group.ok_or(AppError::NotFound("working group"))?,
                child,
            )
        },
    )?;
    Ok(())
}

fn edit_roster(
    state: &AppState,
    owner: Uuid,
    assigned: &[LaneAssignment],
    brief_lead: bool,
    target: impl FnOnce(&mut PgConnection) -> Result<Option<Uuid>, AppError>,
    change: impl FnOnce(&mut PgConnection, Option<&WorkingGroupInfo>) -> Result<(), AppError>,
) -> Result<Option<WorkingGroupInfo>, AppError> {
    run_blocking(|| {
        let _guard = EDIT_LOCKS[(owner.as_u128() % EDIT_LOCKS.len() as u128) as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut conn = state.conn()?;
        let (id, group, notices) = conn.transaction::<_, AppError, _>(|conn| {
            // Match the lock order of lane status writes before updating lanes.
            crate::secrets::redaction::lock_generation(conn)?;
            // All group membership writes for this owner share a lock. Two edits
            // moving a session must diff against the previous committed roster.
            users::table
                .find(owner)
                .select(users::id)
                .for_no_key_update()
                .first::<Uuid>(conn)?;
            let assigned_ids: Vec<_> = assigned.iter().map(|l| l.session_id).collect();
            let mut ids: Vec<Uuid> = lanes::table
                .inner_join(groups::table)
                .filter(groups::owner_id.eq(owner))
                .filter(lanes::session_id.eq_any(assigned_ids))
                .select(lanes::group_id)
                .distinct()
                .load(conn)?;
            let id = target(conn)?;
            ids.extend(id);
            let before = load_groups(conn, owner, Some(&ids))?;
            change(conn, before.iter().find(|g| Some(g.id) == id))?;
            let mut after = load_groups(conn, owner, Some(&ids))?;
            let bodies = change_notices(&before, &after);
            let targets: Vec<Uuid> = sessions::table
                .filter(sessions::user_id.eq(owner))
                .filter(sessions::id.eq_any(bodies.keys().copied().collect::<Vec<_>>()))
                // Legacy groups may contain a scheduled session. A roster edit
                // must never enqueue an extra turn into a cron run.
                .filter(sessions::scheduled_task_id.is_null())
                .select(sessions::id)
                .order_by(sessions::id)
                .load(conn)?;
            let group = after
                .iter()
                .position(|g| Some(g.id) == id)
                .map(|i| after.swap_remove(i));
            let mut notices = Vec::with_capacity(targets.len());
            for target in targets {
                let mut body = bodies[&target].clone();
                if let Some(group) = group
                    .as_ref()
                    .filter(|g| brief_lead && g.lead().is_some_and(|l| l.session_id == target))
                {
                    body = lead_brief(conn, group)?;
                }
                let content = shared::PortalMessage::automated_reminder(
                    "Working group update".to_string(),
                    body,
                )
                .to_json();
                let stored = state.session_manager.store_input(
                    conn,
                    target,
                    EnqueueInput {
                        content,
                        send_mode: None,
                        reasoning_effort: None,
                        client_msg_id: None,
                    },
                    None,
                )?;
                notices.push(stored);
            }
            Ok((id, group, notices))
        })?;
        drop(conn);
        for input in notices {
            state.session_manager.deliver_stored_input(input);
        }
        if id.is_some() {
            state
                .session_manager
                .broadcast_to_user(&owner, shared::ServerToClient::WorkingGroupsChanged);
        }
        Ok(group)
    })
}

/// Only the agent's operating context matters. Reordering cards, status
/// updates and display model changes do not warrant waking a session.
fn change_notices(
    before: &[WorkingGroupInfo],
    after: &[WorkingGroupInfo],
) -> BTreeMap<Uuid, String> {
    let old: HashMap<_, _> = before.iter().map(|g| (g.id, g)).collect();
    let mut notices = BTreeMap::new();
    for group in before {
        for lane in &group.lanes {
            if !after
                .iter()
                .any(|g| g.lanes.iter().any(|l| l.session_id == lane.session_id))
            {
                notices.insert(
                    lane.session_id,
                    format!(
                        "Working group update. You are no longer in the working group \"{}\".",
                        group.name
                    ),
                );
            }
        }
    }
    for group in after {
        let roster = |g: &WorkingGroupInfo| {
            g.lanes
                .iter()
                .map(|l| (l.session_id, l.role))
                .collect::<BTreeMap<_, _>>()
        };
        if old.get(&group.id).is_some_and(|g| {
            g.name == group.name && g.goal == group.goal && roster(g) == roster(group)
        }) {
            continue;
        }
        let mut context = String::new();
        if let Some(goal) = &group.goal {
            context.push_str(&format!("\nGoal: {goal}"));
        }
        context.push_str("\nCurrent roster:");
        for lane in &group.lanes {
            context.push_str(&format!("\n- {} ({})", lane.role.as_str(), lane.session_id));
        }
        for lane in &group.lanes {
            notices.insert(lane.session_id, format!("Working group update. You are a {} in the working group \"{}\". This is a context update only.{}",
                lane.role.as_str(), group.name, if lane.role == LaneRole::Lead { format!("{context}\nUse `agent-portal group blockers` to see which workers need a human decision. The user answers in the worker session.") } else { context.clone() }));
        }
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::pending_inputs;
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};
    use shared::api::CreateWorkingGroupRequest;

    #[tokio::test]
    async fn forks_inherit_a_worker_lane_and_respect_capacity() {
        let Some(pool) = shared_pool() else { return };
        let state = Arc::new(test_app_state(pool.clone()));
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "fork-group").id;
        let lead = insert_session(&mut conn, owner, "lead").id;
        let fork = |source, child| {
            create_group_aware_fork(
                &state,
                source,
                crate::db::session_lifecycle::DesiredSessionDraft {
                    session_id: child,
                    user_id: owner,
                    working_directory: "/tmp".into(),
                    session_name: "fork".into(),
                    hostname: "test".into(),
                    launcher_id: None,
                    client_version: None,
                    launcher_version: None,
                    agent_type: shared::AgentType::Claude,
                    claude_args: vec![],
                    forked_from_session_id: Some(source),
                    fork_point_turn_id: None,
                    fork_create_worktree: false,
                },
                "Fork notice".into(),
            )
        };
        let ungrouped = Uuid::new_v4();
        fork(lead, ungrouped).unwrap();
        assert!(!diesel::select(diesel::dsl::exists(
            lanes::table.filter(lanes::session_id.eq(ungrouped))
        ))
        .get_result::<bool>(&mut conn)
        .unwrap());
        let group = create_group(
            State(state.clone()),
            CurrentUserId(owner),
            Json(CreateWorkingGroupRequest {
                name: "Forks".into(),
                goal: None,
                lanes: vec![LaneAssignment {
                    session_id: lead,
                    role: LaneRole::Lead,
                }],
                summarizer_model: None,
                brief_lead: false,
            }),
        )
        .await
        .unwrap()
        .0;
        let mut parent = lead;
        for _ in 1..shared::api::MAX_GROUP_LANES {
            let child = Uuid::new_v4();
            fork(parent, child).unwrap();
            let roster = load_groups(&mut conn, owner, Some(&[group.id])).unwrap();
            assert_eq!(roster[0].lead().unwrap().session_id, lead);
            let lane = roster[0].lanes.last().unwrap();
            assert_eq!((lane.session_id, lane.role), (child, LaneRole::Worker));
            let prompts = pending_inputs::table
                .filter(pending_inputs::session_id.eq(child))
                .order(pending_inputs::seq_num)
                .select(pending_inputs::content)
                .load::<String>(&mut conn)
                .unwrap();
            assert_eq!(prompts.len(), 2);
            assert!(prompts[0].contains("Fork notice"));
            assert!(prompts[0].contains("is worker"));
            assert!(prompts[1].contains("You are a worker"));
            parent = child;
        }
        let overflow = Uuid::new_v4();
        assert!(matches!(fork(parent, overflow), Err(AppError::Conflict(_))));
        assert!(
            !diesel::select(diesel::dsl::exists(sessions::table.find(overflow)))
                .get_result::<bool>(&mut conn)
                .unwrap()
        );
        diesel::delete(users::table.find(owner))
            .execute(&mut conn)
            .unwrap();
    }

    #[tokio::test]
    async fn later_reminder_failure_rolls_back_roster_and_earlier_reminders() {
        let Some(pool) = shared_pool() else { return };
        let state = Arc::new(test_app_state(pool.clone()));
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "group-reminder-rollback").id;
        let mut recipients = [
            insert_session(&mut conn, owner, "rollbacks-first").id,
            insert_session(&mut conn, owner, "rollbacks-last").id,
        ];
        recipients.sort();
        let [first, last] = recipients;
        diesel::update(sessions::table.find(last))
            .set(sessions::input_seq.eq(i64::MAX))
            .execute(&mut conn)
            .unwrap();
        let (sender, mut receiver) = crate::handlers::websocket::conn_channel(8);
        state
            .session_manager
            .register_session(first.into(), sender, Default::default());

        // The UUID order stages the first reminder before the second
        // recipient's sequence increment overflows. No roster or staged
        // input may survive and no live delivery may escape the transaction.
        let result = create_group(
            State(state.clone()),
            CurrentUserId(owner),
            Json(CreateWorkingGroupRequest {
                name: "Rolled back".into(),
                goal: None,
                lanes: vec![
                    LaneAssignment {
                        session_id: first,
                        role: LaneRole::Lead,
                    },
                    LaneAssignment {
                        session_id: last,
                        role: LaneRole::Worker,
                    },
                ],
                summarizer_model: None,
                brief_lead: false,
            }),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            groups::table
                .filter(groups::owner_id.eq(owner))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            0
        );
        assert_eq!(
            pending_inputs::table
                .filter(pending_inputs::session_id.eq_any(recipients))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            0
        );
        assert_eq!(
            sessions::table
                .find(first)
                .select(sessions::input_seq)
                .first::<i64>(&mut conn)
                .unwrap(),
            0
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        diesel::delete(users::table.find(owner))
            .execute(&mut conn)
            .unwrap();
    }

    #[tokio::test]
    async fn durable_notices_follow_both_rosters_and_skip_display_only_edits() {
        let Some(pool) = shared_pool() else { return };
        let state = Arc::new(test_app_state(pool.clone()));
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "group-changes").id;
        let lead = insert_session(&mut conn, owner, "lead").id;
        let moved = insert_session(&mut conn, owner, "moved").id;
        let lanes = vec![
            LaneAssignment {
                session_id: lead,
                role: LaneRole::Lead,
            },
            LaneAssignment {
                session_id: moved,
                role: LaneRole::Worker,
            },
        ];
        let make = |name: &str, lanes, brief_lead| CreateWorkingGroupRequest {
            name: name.to_owned(),
            goal: None,
            lanes,
            summarizer_model: None,
            brief_lead,
        };
        let create = |req| create_group(State(state.clone()), CurrentUserId(owner), Json(req));
        let first = create(make("First", lanes.clone(), true)).await.unwrap().0;
        let mut reversed = lanes;
        reversed.reverse();
        let Json(updated) = update_group(
            State(state.clone()),
            CurrentUserId(owner),
            Path(first.id),
            Json(UpdateWorkingGroupRequest {
                lanes: Some(reversed),
                summarizer_model: Some("haiku".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(updated.id, first.id);
        let second = create(make(
            "Second",
            vec![LaneAssignment {
                session_id: moved,
                role: LaneRole::Lead,
            }],
            false,
        ))
        .await
        .unwrap()
        .0;
        delete_group(State(state.clone()), CurrentUserId(owner), Path(second.id))
            .await
            .unwrap();

        let read = |conn: &mut PgConnection, target| -> Vec<String> {
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(target))
                .order(pending_inputs::seq_num)
                .select(pending_inputs::content)
                .load::<String>(conn)
                .unwrap()
                .into_iter()
                .map(|row| {
                    let msg: shared::PortalMessage = serde_json::from_str(&row).unwrap();
                    assert!(msg.automated);
                    let text = msg.agent_facing_text().unwrap();
                    assert!(matches!(
                        shared::system_reminder::split_system_reminders(&text).as_slice(),
                        [shared::system_reminder::Segment::Reminder(_)]
                    ));
                    text
                })
                .collect()
        };
        let lead_notices = read(&mut conn, lead);
        assert_eq!(lead_notices.len(), 2);
        assert!(lead_notices[0].contains("Start by planning"));
        assert!(!lead_notices[1].contains(&moved.to_string()));
        let moved_notices = read(&mut conn, moved);
        assert_eq!(moved_notices.len(), 3);
        assert!(moved_notices[0].contains("worker"));
        assert!(moved_notices[1].contains("Second"));
        assert!(!moved_notices[1].contains("Start by planning"));
        assert!(moved_notices[2].contains("no longer"));

        // Offline inputs already have a durable replay row. Registration
        // must not flush a duplicate copy from its in-memory frame queue.
        let (tx, mut rx) = crate::handlers::websocket::conn_channel(8);
        state
            .session_manager
            .register_session(moved.into(), tx, Default::default());
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
}
