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

pub(super) fn validate(task: &ScheduledTask) -> Result<(), AppError> {
    if target(&task.hostname)?.is_none() {
        return Ok(());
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
        if automatic && !due(&task, Utc::now()) {
            return Ok(());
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
