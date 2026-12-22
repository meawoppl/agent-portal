//! Shared computers have no per-user launcher cron; the backend owns their clock.
use super::*;
use crate::handlers::websocket::EnqueueInput;
use crate::schema::sessions;
use shared::api::LaunchRequest;

pub(super) fn target(hostname: &str) -> Result<Option<Uuid>, AppError> {
    hostname
        .strip_prefix("shared/")
        .map(|id| {
            Uuid::parse_str(id).map_err(|_| AppError::BadRequest("Invalid shared computer id"))
        })
        .transpose()
}

fn validate(task: &ScheduledTask) -> Result<(), AppError> {
    if target(&task.hostname)?.is_none() {
        return Ok(());
    }
    if !matches!(task.agent_type.as_str(), "claude" | "codex") {
        return Err(AppError::BadRequest(
            "Shared schedules support Claude and Codex",
        ));
    }
    if task.session_mode != "fresh"
        || task.working_directory != "/workspace"
        || task.worktree_mode != "none"
        || !task.claude_args.0.is_empty()
    {
        return Err(AppError::BadRequest("Shared schedules require fresh sessions in /workspace without worktrees or custom arguments"));
    }
    Cron::from_str(&task.cron_expression)
        .map_err(|_| AppError::BadRequest("Invalid shared schedule"))?;
    task.timezone
        .parse::<chrono_tz::Tz>()
        .map_err(|_| AppError::BadRequest("Invalid time zone"))?;
    Ok(())
}

/// Configuration never reserves capacity. Re-check the grant at execution too.
pub(super) fn validate_configuration(
    conn: &mut PgConnection,
    task: &ScheduledTask,
) -> Result<(), AppError> {
    validate(task)?;
    if task.enabled {
        if let Some(host) = target(&task.hostname)? {
            crate::handlers::shared_hosts::authorize_worker_user(conn, task.user_id, host)?;
        }
    }
    Ok(())
}

fn due(task: &ScheduledTask, now: DateTime<Utc>) -> bool {
    let Some(zone) = task.timezone.parse::<chrono_tz::Tz>().ok() else {
        return false;
    };
    let baseline = task
        .last_run_at
        .unwrap_or(task.updated_at)
        .max(task.updated_at)
        .and_utc()
        .max(now - Duration::minutes(1));
    Cron::from_str(&task.cron_expression)
        .ok()
        .and_then(|cron| {
            cron.find_next_occurrence(&baseline.with_timezone(&zone), false)
                .ok()
        })
        .is_some_and(|next| next <= now)
}

/// Task lock, last_run_at receipt, worker admission, run and initial input commit together.
pub(super) fn fire(
    conn: &mut PgConnection,
    state: &AppState,
    owner: Uuid,
    id: Uuid,
    automatic: bool,
) -> Result<(), AppError> {
    conn.transaction(|conn| {
        let task = scheduled_tasks::table
            .find(id)
            .filter(scheduled_tasks::user_id.eq(owner))
            .for_update()
            .first::<ScheduledTask>(conn)?;
        let host = target(&task.hostname)?.ok_or(AppError::Conflict("Task target changed"))?;
        if !task.enabled {
            return Err(AppError::Conflict("Enable this task before running it"));
        }
        if automatic {
            // record_started persists PostgreSQL NOW() as the receipt. Use
            // that same transaction timestamp even if acquiring the task lock
            // spanned a minute boundary or a backend clock is skewed.
            let now = diesel::select(diesel::dsl::now).get_result::<NaiveDateTime>(conn)?;
            if !due(&task, now.and_utc()) {
                return Ok(());
            }
        }
        validate(&task)?;
        let req = LaunchRequest {
            launch: task_to_fields(&task).launch,
            launcher_id: Some(host),
            name: Some(task.name.clone()),
            create_worktree: false,
            plugin_selection: None,
        };
        let session =
            crate::handlers::shared_dispatch::enqueue(conn, owner, host, &req)?.session_id;
        diesel::update(sessions::table.find(session))
            .set(sessions::scheduled_task_id.eq(id))
            .execute(conn)?;
        crate::scheduled_runs::record_started(
            conn,
            owner,
            id,
            session,
            Some(Uuid::new_v4()),
            false,
        )?;
        state.session_manager.store_input(
            conn,
            session,
            EnqueueInput {
                content: serde_json::Value::String(task.prompt),
                send_mode: None,
                reasoning_effort: None,
                client_msg_id: None,
            },
            None,
        )?;
        Ok(())
    })
}

pub(crate) async fn tick(state: Arc<AppState>) {
    let app = state.clone();
    let result = state
        .with_db(move |conn| {
            let tasks = scheduled_tasks::table
                .filter(scheduled_tasks::hostname.like("shared/%"))
                .filter(scheduled_tasks::enabled.eq(true))
                .load::<ScheduledTask>(conn)?;
            for task in tasks.into_iter().filter(|task| due(task, Utc::now())) {
                if let Err(err) = fire(conn, &app, task.user_id, task.id, true) {
                    warn!(task=%task.id,?err,"Shared schedule firing deferred");
                }
            }
            Ok(())
        })
        .await;
    if let Err(err) = result {
        warn!(?err, "Shared schedule tick failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipt_and_edits_prevent_replaying_a_due_slot() {
        let at = |minute, second| {
            chrono::NaiveDate::from_ymd_opt(2026, 12, 22)
                .unwrap()
                .and_hms_opt(17, minute, second)
                .unwrap()
                .and_utc()
        };
        let mut task = super::super::tests::task("0 9 * * *", "America/Los_Angeles");
        task.updated_at = (at(0, 0) - Duration::hours(2)).naive_utc();
        assert!(due(&task, at(0, 5)));
        assert!(!due(&task, at(1, 5)));
        task.last_run_at = Some(at(0, 5).naive_utc());
        assert!(!due(&task, at(0, 25)));
        task.last_run_at = None;
        task.updated_at = at(0, 1).naive_utc();
        assert!(!due(&task, at(0, 25)));
    }

    #[tokio::test]
    async fn missing_shared_host_rolls_back_run_and_seed() {
        use crate::test_support::{insert_user, shared_pool, test_app_state};
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool.clone());
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "shared-schedule").id;
        let task = diesel::insert_into(scheduled_tasks::table)
            .values((
                scheduled_tasks::user_id.eq(owner),
                scheduled_tasks::name.eq("Test"),
                scheduled_tasks::cron_expression.eq("* * * * *"),
                scheduled_tasks::hostname.eq(format!("shared/{}", Uuid::new_v4())),
                scheduled_tasks::working_directory.eq("/workspace"),
                scheduled_tasks::prompt.eq("hello"),
            ))
            .returning(scheduled_tasks::id)
            .get_result(&mut conn)
            .unwrap();
        assert!(fire(&mut conn, &state, owner, task, false).is_err());
        assert_eq!(
            scheduled_tasks::table
                .find(task)
                .select(scheduled_tasks::last_run_at)
                .first::<Option<NaiveDateTime>>(&mut conn)
                .unwrap(),
            None
        );
        assert_eq!(
            sessions::table
                .filter(sessions::user_id.eq(owner))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            0
        );
    }
    #[tokio::test]
    async fn successful_firing_records_one_worker_one_run_and_one_input() {
        use crate::schema::{pending_inputs, scheduled_task_runs};
        use crate::test_support::{insert_user, shared_pool, test_app_state};
        let Some(pool) = shared_pool() else { return };
        let state = test_app_state(pool.clone());
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "shared-schedule-positive").id;
        let host = Uuid::new_v4();
        diesel::sql_query("INSERT INTO shared_hosts (id,name,owner_user_id,max_sessions,machine_token_hash,last_seen_at) VALUES ($1,'schedule fixture',$2,1,$3,now())")
            .bind::<diesel::sql_types::Uuid,_>(host).bind::<diesel::sql_types::Uuid,_>(owner).bind::<diesel::sql_types::Text,_>(host.to_string()).execute(&mut conn).unwrap();
        let task = diesel::insert_into(scheduled_tasks::table)
            .values((
                scheduled_tasks::user_id.eq(owner),
                scheduled_tasks::name.eq("Test"),
                scheduled_tasks::cron_expression.eq("* * * * *"),
                scheduled_tasks::hostname.eq(format!("shared/{host}")),
                scheduled_tasks::working_directory.eq("/workspace"),
                scheduled_tasks::prompt.eq("Run daily checks"),
            ))
            .returning(scheduled_tasks::id)
            .get_result(&mut conn)
            .unwrap();
        fire(&mut conn, &state, owner, task, false).unwrap();
        // At capacity the next manual attempt must roll back without creating a second session.
        assert!(fire(&mut conn, &state, owner, task, false).is_err());
        let session = sessions::table
            .filter(sessions::scheduled_task_id.eq(task))
            .select(sessions::id)
            .get_result::<Uuid>(&mut conn)
            .unwrap();
        assert_eq!(
            scheduled_task_runs::table
                .filter(scheduled_task_runs::task_id.eq(task))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            1
        );
        assert_eq!(
            pending_inputs::table
                .filter(pending_inputs::session_id.eq(session))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            1
        );

        // A scheduled task does not retain a right to launch when the host
        // moves out of the user's audience or is drained, even with spare slots.
        use diesel::sql_types::Uuid as DbUuid;
        let other = insert_user(&mut conn, "schedule-new-owner").id;
        diesel::sql_query("UPDATE shared_hosts SET owner_user_id=$1,max_sessions=10 WHERE id=$2")
            .bind::<DbUuid, _>(other)
            .bind::<DbUuid, _>(host)
            .execute(&mut conn)
            .unwrap();
        assert!(fire(&mut conn, &state, owner, task, false).is_err());
        diesel::sql_query("UPDATE shared_hosts SET owner_user_id=$1,draining=true WHERE id=$2")
            .bind::<DbUuid, _>(owner)
            .bind::<DbUuid, _>(host)
            .execute(&mut conn)
            .unwrap();
        assert!(fire(&mut conn, &state, owner, task, false).is_err());
        assert_eq!(
            scheduled_task_runs::table
                .filter(scheduled_task_runs::task_id.eq(task))
                .count()
                .get_result::<i64>(&mut conn)
                .unwrap(),
            1
        );
    }
}
