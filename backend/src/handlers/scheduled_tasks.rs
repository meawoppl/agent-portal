//! Scheduled Task Management Handlers
//!
//! CRUD endpoints for managing scheduled (cron) tasks.

pub mod access_cards;
pub mod agent_access;
pub(crate) mod shared_host;

use axum::{
    extract::{Path, State},
    Json,
};
use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use croner::Cron;
use diesel::prelude::*;
use shared::api::{
    CreateScheduledTaskRequest, ScheduledTaskInfo, ScheduledTaskListResponse,
    ScheduledTaskOccurrence, ScheduledTaskRun, ScheduledTaskRunsResponse,
    UpcomingScheduledTasksResponse, UpdateScheduledTaskRequest,
};
use shared::{
    AgentType, LaunchSpec, ScheduledTaskConfig, ScheduledTaskFields, ServerToLauncher, WorktreeMode,
};
use std::{str::FromStr, sync::Arc};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    auth::CurrentUserId,
    errors::AppError,
    handlers::responses::EmptyResponse,
    models::{JsonVec, NewScheduledTask, ScheduledTask, ScheduledTaskChangeset, Session},
    scheduled_runs::{self, RunRecord},
    schema::scheduled_tasks,
    AppState,
};

/// Extract the shared scheduled-task fields from a ScheduledTask model.
fn task_to_fields(t: &ScheduledTask) -> ScheduledTaskFields {
    ScheduledTaskFields {
        name: t.name.clone(),
        cron_expression: t.cron_expression.clone(),
        timezone: t.timezone.clone(),
        launch: LaunchSpec {
            working_directory: t.working_directory.clone(),
            session_name: t.session_name.clone(),
            claude_args: t.claude_args.0.clone(),
            agent_type: AgentType::parse_or_default(&t.agent_type),
            worktree: match t.worktree_mode.as_str() {
                "repo" => WorktreeMode::Repo {
                    branch: t.worktree_branch.clone(),
                },
                "scratch" => WorktreeMode::Scratch {
                    branch: t.worktree_branch.clone(),
                },
                _ => WorktreeMode::None,
            },
        },
        prompt: t.prompt.clone(),
        max_runtime_minutes: t.max_runtime_minutes,
        session_mode: t.session_mode.parse().unwrap_or_default(),
    }
}

/// Convert a ScheduledTask model to a ScheduledTaskInfo API response.
fn task_to_info(t: ScheduledTask) -> ScheduledTaskInfo {
    let missed_fire_at = missed_fire_at(&t, Utc::now()).map(|time| time.to_rfc3339());
    ScheduledTaskInfo {
        id: t.id,
        fields: task_to_fields(&t),
        hostname: t.hostname,
        enabled: t.enabled,
        last_session_id: t.last_session_id,
        last_run_at: t.last_run_at.map(|dt| dt.and_utc().to_rfc3339()),
        missed_fire_at,
        created_at: t.created_at.and_utc().to_rfc3339(),
        updated_at: t.updated_at.and_utc().to_rfc3339(),
    }
}

fn missed_fire_at(task: &ScheduledTask, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if !task.enabled {
        return None;
    }
    let cron = Cron::from_str(&task.cron_expression).ok()?;
    let canonical = shared::timezone::canonicalize_timezone(&task.timezone);
    let timezone = canonical.parse::<chrono_tz::Tz>().unwrap_or(chrono_tz::UTC);
    // An edit or re-enable starts a new expectation. Leave two minutes after
    // the expected tick for the launcher to provision and register the proxy.
    let baseline = task
        .last_run_at
        .map_or(task.updated_at, |last| last.max(task.updated_at));
    let next = cron
        .find_next_occurrence(&baseline.and_utc().with_timezone(&timezone), false)
        .ok()?
        .with_timezone(&Utc);
    (now >= next + Duration::minutes(2)).then_some(next)
}

fn validate_cron_expression(cron_expression: &str) -> Result<(), AppError> {
    let cron_fields: Vec<&str> = cron_expression.split_whitespace().collect();
    if cron_fields.len() != 5 {
        return Err(AppError::BadRequest("Invalid cron expression"));
    }
    Ok(())
}

fn launcher_supports_task(launcher: &shared::LauncherInfo, task: &ScheduledTask) -> bool {
    let has = |capability: &str| launcher.capabilities.iter().any(|item| item == capability);
    match task.worktree_mode.as_str() {
        "repo" => has(shared::LAUNCHER_CAPABILITY_CREATE_WORKTREE),
        "scratch" => has(shared::LAUNCHER_CAPABILITY_SCRATCH_WORKTREE),
        _ => true,
    }
}

const UPCOMING_WINDOW_HOURS: i64 = 72;
const MAX_UPCOMING_OCCURRENCES: usize = 10_000;

fn upcoming_for_task(
    task: &ScheduledTask,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    remaining: usize,
) -> Vec<ScheduledTaskOccurrence> {
    let Ok(cron) = Cron::from_str(&task.cron_expression) else {
        return Vec::new();
    };
    let canonical = shared::timezone::canonicalize_timezone(&task.timezone);
    let timezone = canonical.parse::<chrono_tz::Tz>().unwrap_or(chrono_tz::UTC);
    let mut cursor = starts_at.with_timezone(&timezone);
    let mut occurrences = Vec::new();

    while occurrences.len() < remaining {
        let Ok(next) = cron.find_next_occurrence(&cursor, false) else {
            break;
        };
        let next_utc = next.with_timezone(&Utc);
        if next_utc > ends_at {
            break;
        }
        occurrences.push(ScheduledTaskOccurrence {
            task_id: task.id,
            task_name: task.name.clone(),
            hostname: task.hostname.clone(),
            agent_type: AgentType::parse_or_default(&task.agent_type),
            scheduled_for: next_utc.to_rfc3339(),
        });
        cursor = next;
    }

    occurrences
}

/// Convert a ScheduledTask model to a ScheduledTaskConfig protocol message.
pub(crate) fn task_to_config(t: &ScheduledTask) -> ScheduledTaskConfig {
    ScheduledTaskConfig {
        id: t.id,
        fields: task_to_fields(t),
        enabled: t.enabled,
        last_session_id: t.last_session_id,
    }
}

/// Load a user's enabled scheduled tasks. Returns None if no DB connection.
fn load_enabled_tasks(app_state: &AppState, user_id: Uuid) -> Option<Vec<ScheduledTask>> {
    match app_state.db_pool.get() {
        Ok(mut conn) => Some(
            scheduled_tasks::table
                .filter(scheduled_tasks::user_id.eq(user_id))
                .filter(scheduled_tasks::enabled.eq(true))
                .filter(scheduled_tasks::hostname.not_like("shared/%"))
                .load(&mut conn)
                .unwrap_or_default(),
        ),
        Err(e) => {
            error!("Failed to get DB connection for ScheduleSync: {}", e);
            None
        }
    }
}

/// Send ScheduleSync to all connected launchers for a user.
/// Filters tasks by launcher hostname.
fn send_schedule_sync(app_state: &AppState, user_id: Uuid) {
    let Some(tasks) = load_enabled_tasks(app_state, user_id) else {
        return;
    };

    let launchers = app_state.session_manager.get_launchers_for_user(&user_id);
    for launcher in launchers {
        let filtered: Vec<ScheduledTaskConfig> = tasks
            .iter()
            .filter(|t| t.hostname == launcher.hostname)
            .filter(|task| launcher_supports_task(&launcher, task))
            .map(task_to_config)
            .collect();

        if app_state.session_manager.send_to_launcher(
            &launcher.launcher_id,
            ServerToLauncher::ScheduleSync { tasks: filtered },
        ) {
            info!(
                "Sent ScheduleSync to launcher '{}' ({})",
                launcher.launcher_name, launcher.launcher_id
            );
        }
    }
}

/// Send the initial ScheduleSync to a single newly-registered launcher.
/// Filters the user's enabled tasks by the launcher's hostname and, unlike
/// the broadcast in `send_schedule_sync`, sends nothing when no tasks match.
pub(crate) fn send_initial_schedule_sync(
    app_state: &AppState,
    user_id: Uuid,
    launcher_id: Uuid,
    hostname: &str,
    launcher_name: &str,
) {
    let Some(tasks) = load_enabled_tasks(app_state, user_id) else {
        return;
    };

    let task_configs: Vec<ScheduledTaskConfig> = tasks
        .iter()
        .filter(|t| t.hostname == hostname)
        .filter(|task| match task.worktree_mode.as_str() {
            "repo" => app_state.session_manager.launcher_supports_capability(
                launcher_id,
                shared::LAUNCHER_CAPABILITY_CREATE_WORKTREE,
            ),
            "scratch" => app_state.session_manager.launcher_supports_capability(
                launcher_id,
                shared::LAUNCHER_CAPABILITY_SCRATCH_WORKTREE,
            ),
            _ => true,
        })
        .map(task_to_config)
        .collect();

    if task_configs.is_empty() {
        return;
    }

    let count = task_configs.len();
    if app_state.session_manager.send_to_launcher(
        &launcher_id,
        ServerToLauncher::ScheduleSync {
            tasks: task_configs,
        },
    ) {
        info!(
            "Sent initial ScheduleSync with {} tasks to launcher '{}'",
            count, launcher_name
        );
    }
}

// ============================================================================
// Core handlers
// ============================================================================

/// GET /api/scheduled-tasks
pub async fn list_tasks_handler(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
) -> Result<Json<ScheduledTaskListResponse>, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let mut conn = app_state.conn()?;

    let tasks: Vec<ScheduledTask> = scheduled_tasks::table
        .filter(scheduled_tasks::user_id.eq(user_id))
        .order(scheduled_tasks::created_at.desc())
        .load(&mut conn)?;

    let infos: Vec<ScheduledTaskInfo> = tasks.into_iter().map(task_to_info).collect();
    Ok(Json(ScheduledTaskListResponse { tasks: infos }))
}

/// GET /api/scheduled-tasks/upcoming — enabled firings in the next 72 hours.
pub async fn upcoming_tasks_handler(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
) -> Result<Json<UpcomingScheduledTasksResponse>, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let mut conn = app_state.conn()?;
    let tasks: Vec<ScheduledTask> = scheduled_tasks::table
        .filter(scheduled_tasks::user_id.eq(user_id))
        .filter(scheduled_tasks::enabled.eq(true))
        .load(&mut conn)?;
    let starts_at = Utc::now();
    let ends_at = starts_at + Duration::hours(UPCOMING_WINDOW_HOURS);
    let mut occurrences = Vec::new();

    for task in &tasks {
        let remaining = (MAX_UPCOMING_OCCURRENCES + 1).saturating_sub(occurrences.len());
        if remaining == 0 {
            break;
        }
        occurrences.extend(upcoming_for_task(task, starts_at, ends_at, remaining));
    }
    occurrences.sort_by(|a, b| a.scheduled_for.cmp(&b.scheduled_for));
    let truncated = occurrences.len() > MAX_UPCOMING_OCCURRENCES;
    occurrences.truncate(MAX_UPCOMING_OCCURRENCES);

    Ok(Json(UpcomingScheduledTasksResponse {
        starts_at: starts_at.to_rfc3339(),
        ends_at: ends_at.to_rfc3339(),
        occurrences,
        schedules: tasks
            .into_iter()
            .map(|task| (task.id, (task.cron_expression, task.timezone)))
            .collect(),
        truncated,
    }))
}

/// POST /api/scheduled-tasks
pub async fn create_task_handler(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
    Json(req): Json<CreateScheduledTaskRequest>,
) -> Result<Json<ScheduledTaskInfo>, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    if let Err(err) = validate_cron_expression(&req.fields.cron_expression) {
        warn!("Invalid cron expression: {}", req.fields.cron_expression);
        return Err(err);
    }

    let mut conn = app_state.conn()?;

    let launch = req.fields.launch;
    let worktree_branch = launch.worktree.branch().map(str::to_string);
    let worktree_mode = match launch.worktree {
        WorktreeMode::None => "none",
        WorktreeMode::Repo { .. } => "repo",
        WorktreeMode::Scratch { .. } => "scratch",
    };
    let new_task = NewScheduledTask {
        user_id,
        name: req.fields.name,
        cron_expression: req.fields.cron_expression,
        // Normalize abbreviations (PST/EST/…) to IANA so the launcher's
        // chrono_tz parse succeeds instead of silently using UTC (#1064).
        timezone: shared::timezone::canonicalize_timezone(&req.fields.timezone),
        hostname: req.hostname,
        working_directory: launch.working_directory,
        prompt: req.fields.prompt,
        claude_args: launch.claude_args.into(),
        agent_type: launch.agent_type.as_str().to_string(),
        worktree_mode: worktree_mode.to_string(),
        worktree_branch,
        session_name: launch.session_name,
        max_runtime_minutes: req.fields.max_runtime_minutes,
        session_mode: req.fields.session_mode.as_str().to_string(),
    };

    let saved = conn.transaction::<_, AppError, _>(|conn| {
        let saved: ScheduledTask = diesel::insert_into(scheduled_tasks::table)
            .values(&new_task)
            .get_result(conn)?;
        shared_host::validate_configuration(conn, &saved)?;
        Ok(saved)
    })?;

    info!("Created scheduled task '{}' ({})", saved.name, saved.id);

    // Notify connected launchers
    send_schedule_sync(&app_state, user_id);

    Ok(Json(task_to_info(saved)))
}

/// PATCH /api/scheduled-tasks/:id
pub async fn update_task_handler(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
    Path(task_id): Path<Uuid>,
    Json(req): Json<UpdateScheduledTaskRequest>,
) -> Result<Json<ScheduledTaskInfo>, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let mut conn = app_state.conn()?;

    let updated = update_task(&mut conn, user_id, task_id, req)?;
    drop(conn);
    send_schedule_sync(&app_state, user_id);
    Ok(Json(task_to_info(updated)))
}

fn update_task(
    conn: &mut PgConnection,
    user_id: Uuid,
    task_id: Uuid,
    req: UpdateScheduledTaskRequest,
) -> Result<ScheduledTask, AppError> {
    // Validate cron if provided
    if let Some(ref cron) = req.cron_expression {
        if let Err(err) = validate_cron_expression(cron) {
            warn!("Invalid cron expression in update: {}", cron);
            return Err(err);
        }
    }

    let (worktree_mode, worktree_branch) = match req.worktree {
        Some(WorktreeMode::None) => (Some("none".to_string()), Some(None)),
        Some(WorktreeMode::Repo { branch }) => (Some("repo".to_string()), Some(branch)),
        Some(WorktreeMode::Scratch { branch }) => (Some("scratch".to_string()), Some(branch)),
        None => (None, None),
    };
    let changeset = ScheduledTaskChangeset {
        name: req.name,
        cron_expression: req.cron_expression,
        // Normalize abbreviations to IANA on update too (#1064).
        timezone: req
            .timezone
            .map(|tz| shared::timezone::canonicalize_timezone(&tz)),
        hostname: req.hostname,
        working_directory: req.working_directory,
        prompt: req.prompt,
        claude_args: req.claude_args.map(JsonVec::from),
        agent_type: req.agent_type.map(|at| at.as_str().to_string()),
        enabled: req.enabled,
        max_runtime_minutes: req.max_runtime_minutes,
        session_mode: req.session_mode.map(|m| m.as_str().to_string()),
        worktree_mode,
        worktree_branch,
        session_name: req
            .session_name
            .map(|name| shared::strings::owned_non_blank(&name)),
    };

    let updated = conn.transaction::<_, AppError, _>(|conn| {
        let updated: ScheduledTask = diesel::update(
            scheduled_tasks::table
                .filter(scheduled_tasks::id.eq(task_id))
                .filter(scheduled_tasks::user_id.eq(user_id)),
        )
        .set((&changeset, scheduled_tasks::updated_at.eq(diesel::dsl::now)))
        .get_result(conn)
        .optional()?
        .ok_or(AppError::NotFound("scheduled task"))?;

        shared_host::validate_configuration(conn, &updated)?;
        Ok(updated)
    })?;
    info!("Updated scheduled task '{}' ({})", updated.name, updated.id);
    Ok(updated)
}

/// DELETE /api/scheduled-tasks/:id
pub async fn delete_task_handler(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
    Path(task_id): Path<Uuid>,
) -> Result<EmptyResponse, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let mut conn = app_state.conn()?;

    // Verify ownership
    let task: ScheduledTask = scheduled_tasks::table
        .filter(scheduled_tasks::id.eq(task_id))
        .filter(scheduled_tasks::user_id.eq(user_id))
        .first(&mut conn)
        .map_err(|_| AppError::NotFound("scheduled task"))?;

    // Clear scheduled_task_id on any sessions referencing this task
    use crate::schema::sessions;
    let _ = diesel::update(sessions::table.filter(sessions::scheduled_task_id.eq(task_id)))
        .set(sessions::scheduled_task_id.eq(None::<Uuid>))
        .execute(&mut conn);

    diesel::delete(scheduled_tasks::table.filter(scheduled_tasks::id.eq(task_id)))
        .execute(&mut conn)?;

    info!("Deleted scheduled task '{}' ({})", task.name, task_id);

    // Notify connected launchers
    send_schedule_sync(&app_state, user_id);

    Ok(EmptyResponse::NO_CONTENT)
}

/// Request one immediate run through the task's configured scheduler.
pub async fn run_task_now(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
    Path(task_id): Path<Uuid>,
) -> Result<EmptyResponse, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let task = scheduled_tasks::table
        .filter(scheduled_tasks::id.eq(task_id))
        .filter(scheduled_tasks::user_id.eq(user_id))
        .first::<ScheduledTask>(&mut *app_state.conn()?)
        .optional()?
        .ok_or(AppError::NotFound("scheduled task"))?;
    if !task.enabled {
        return Err(AppError::Conflict("Enable this task before running it"));
    }

    if shared_host::target(&task.hostname)?.is_some() {
        let state = app_state.clone();
        app_state
            .with_db(move |conn| shared_host::fire(conn, &state, user_id, task_id, false))
            .await?;
        return Ok(EmptyResponse::NO_CONTENT);
    }
    let launcher = app_state
        .session_manager
        .get_launchers_for_user(&user_id)
        .into_iter()
        .find(|launcher| launcher.hostname == task.hostname)
        .ok_or(AppError::ServiceUnavailable(
            "The task's launcher is offline",
        ))?;
    if !launcher_supports_task(&launcher, &task)
        || !launcher
            .capabilities
            .iter()
            .any(|capability| capability == shared::LAUNCHER_CAPABILITY_RUN_SCHEDULED_TASK)
    {
        return Err(AppError::Conflict(
            "Update the task's launcher to use Run now",
        ));
    }
    if !app_state.session_manager.send_to_launcher(
        &launcher.launcher_id,
        ServerToLauncher::RunScheduledTask { task_id },
    ) {
        return Err(AppError::ServiceUnavailable(
            "Could not reach the task's launcher",
        ));
    }
    Ok(EmptyResponse::NO_CONTENT)
}

/// GET /api/scheduled-tasks/:id/runs
pub async fn list_runs_handler(
    State(app_state): State<Arc<AppState>>,
    CurrentUserId(user_id): CurrentUserId,
    headers: axum::http::HeaderMap,
    Path(task_id): Path<Uuid>,
) -> Result<Json<ScheduledTaskRunsResponse>, AppError> {
    crate::auth::require_manual_launch_credential(&app_state, &headers)?;
    let mut conn = app_state.conn()?;

    // Verify task ownership
    scheduled_tasks::table
        .filter(scheduled_tasks::id.eq(task_id))
        .filter(scheduled_tasks::user_id.eq(user_id))
        .select(scheduled_tasks::id)
        .first::<Uuid>(&mut conn)
        .map_err(|_| AppError::NotFound("scheduled task"))?;

    use crate::schema::{pending_permission_requests, sessions};
    let awaiting_permission = diesel::dsl::exists(
        pending_permission_requests::table
            .filter(pending_permission_requests::session_id.eq(sessions::id)),
    );
    let sessions = sessions::table
        .filter(sessions::scheduled_task_id.eq(task_id))
        .order(sessions::created_at.desc())
        .limit(RUNS_LIMIT)
        .select((Session::as_select(), awaiting_permission))
        .load::<(Session, bool)>(&mut conn)?;
    let records = scheduled_runs::recent_runs(&mut conn, user_id, task_id, RUNS_LIMIT)?;

    let mut runs = merge_runs(&records, &sessions);
    if runs.iter().any(|run| run.report_summary.is_some()) {
        let rules = crate::secrets::redaction::snapshot_for_user(&mut conn, user_id)?;
        for summary in runs
            .iter_mut()
            .filter_map(|run| run.report_summary.as_mut())
        {
            *summary = rules.redact_str(summary);
        }
    }
    Ok(Json(ScheduledTaskRunsResponse { runs }))
}

const RUNS_LIMIT: i64 = 50;

/// Recorded runs, plus live sessions that have no record (they started
/// before runs were recorded), newest first. A fresh-mode run's session is
/// deleted when it completes, so most records have no session left.
fn merge_runs(records: &[RunRecord], sessions: &[(Session, bool)]) -> Vec<ScheduledTaskRun> {
    let mut runs: Vec<(NaiveDateTime, ScheduledTaskRun)> = records
        .iter()
        .map(|r| {
            let live = sessions.iter().find(|(s, _)| s.id == r.session_id);
            (r.started_at, run_info(r, live))
        })
        .chain(
            sessions
                .iter()
                .filter(|(s, _)| !records.iter().any(|r| r.session_id == s.id))
                .map(|(s, awaiting)| (s.created_at, session_run_info(s, *awaiting))),
        )
        .collect();
    runs.sort_by_key(|run| std::cmp::Reverse(run.0));
    runs.truncate(RUNS_LIMIT as usize);
    runs.into_iter().map(|(_, run)| run).collect()
}

fn session_is_active(s: &Session) -> bool {
    s.status == shared::SessionStatus::Active.as_str()
}

fn run_info(r: &RunRecord, live: Option<&(Session, bool)>) -> ScheduledTaskRun {
    let active = r.ended_at.is_none() && live.is_some_and(|(s, _)| session_is_active(s));
    ScheduledTaskRun {
        run_id: Some(r.id),
        session_removed: live.is_none(),
        session_id: r.session_id,
        user_id: r.user_id,
        started_at: r.started_at.and_utc().to_rfc3339(),
        active,
        awaiting_permission: active && live.is_some_and(|(_, awaiting)| *awaiting),
        archived: live.is_some_and(|(s, _)| s.archived_at.is_some()),
        ended_at: r.ended_at.map(|t| t.and_utc().to_rfc3339()),
        duration_secs: r.duration_secs.and_then(|d| u64::try_from(d).ok()),
        outcome: r.outcome.as_deref().and_then(|o| o.parse().ok()),
        turns: r.turns.and_then(|t| u32::try_from(t).ok()),
        exit_code: r.exit_code,
        reported_success: r.reported_success,
        report_summary: r.report_summary.clone(),
    }
}

fn session_run_info(s: &Session, awaiting_permission: bool) -> ScheduledTaskRun {
    let active = session_is_active(s);
    ScheduledTaskRun {
        run_id: None,
        session_removed: false,
        session_id: s.id,
        user_id: s.user_id,
        started_at: s.created_at.and_utc().to_rfc3339(),
        active,
        awaiting_permission: active && awaiting_permission,
        archived: s.archived_at.is_some(),
        ended_at: None,
        duration_secs: None,
        outcome: None,
        turns: None,
        exit_code: None,
        reported_success: None,
        report_summary: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn task(cron_expression: &str, timezone: &str) -> ScheduledTask {
        let now = Utc::now().naive_utc();
        ScheduledTask {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            name: "Morning check".to_string(),
            cron_expression: cron_expression.to_string(),
            timezone: timezone.to_string(),
            hostname: "workstation".to_string(),
            working_directory: "/tmp".to_string(),
            prompt: "check".to_string(),
            claude_args: JsonVec::default(),
            agent_type: "codex".to_string(),
            enabled: true,
            max_runtime_minutes: 30,
            last_session_id: None,
            last_run_at: None,
            created_at: now,
            updated_at: now,
            session_mode: "fresh".to_string(),
            worktree_mode: "none".to_string(),
            worktree_branch: None,
            session_name: None,
        }
    }

    #[test]
    fn invalid_cron_validation_is_bad_request() {
        let err = validate_cron_expression("* * *").unwrap_err();
        assert!(matches!(
            err,
            AppError::BadRequest("Invalid cron expression")
        ));
    }

    #[test]
    fn valid_cron_validation_accepts_five_fields() {
        validate_cron_expression("*/5 * * * *").unwrap();
    }

    #[test]
    fn overdue_starts_after_the_next_cron_tick_and_launch_grace() {
        let at = |time| {
            DateTime::parse_from_rfc3339(time)
                .unwrap()
                .with_timezone(&Utc)
        };
        let mut schedule = task("0 9 * * *", "America/Los_Angeles");
        schedule.updated_at = at("2026-09-02T15:00:00Z").naive_utc();
        schedule.last_run_at = Some(at("2026-09-01T16:00:00Z").naive_utc());
        assert_eq!(missed_fire_at(&schedule, at("2026-09-02T16:01:59Z")), None);
        assert_eq!(
            missed_fire_at(&schedule, at("2026-09-02T16:02:00Z")),
            Some(at("2026-09-02T16:00:00Z"))
        );
        schedule.enabled = false;
        assert_eq!(missed_fire_at(&schedule, at("2026-09-03T16:02:00Z")), None);
    }

    #[test]
    fn upcoming_occurrences_are_bounded_and_chronological() {
        let starts_at = DateTime::parse_from_rfc3339("2026-09-02T12:34:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let occurrences = upcoming_for_task(
            &task("0 * * * *", "UTC"),
            starts_at,
            starts_at + Duration::hours(3),
            10,
        );
        let times = occurrences
            .iter()
            .map(|occurrence| occurrence.scheduled_for.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            times,
            [
                "2026-09-02T13:00:00+00:00",
                "2026-09-02T14:00:00+00:00",
                "2026-09-02T15:00:00+00:00",
            ]
        );
    }

    #[test]
    fn upcoming_occurrences_apply_the_task_timezone() {
        let starts_at = DateTime::parse_from_rfc3339("2026-09-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let occurrences = upcoming_for_task(
            &task("0 9 * * *", "America/Los_Angeles"),
            starts_at,
            starts_at + Duration::hours(24),
            10,
        );
        assert_eq!(occurrences.len(), 1);
        assert_eq!(occurrences[0].scheduled_for, "2026-09-02T16:00:00+00:00");
    }

    fn record(minute: u32, outcome: Option<&str>) -> RunRecord {
        let started_at = chrono::NaiveDate::from_ymd_opt(2026, 12, 9)
            .unwrap()
            .and_hms_opt(12, minute, 0)
            .unwrap();
        RunRecord {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            user_id: Uuid::nil(),
            started_at,
            ended_at: outcome.map(|_| started_at + Duration::minutes(1)),
            duration_secs: outcome.map(|_| 60),
            exit_code: outcome.map(|_| 0),
            outcome: outcome.map(str::to_string),
            turns: outcome.map(|_| 1),
            reported_success: None,
            report_summary: None,
        }
    }

    /// A completed fresh-mode run has no session left; its record alone
    /// carries the outcome.
    #[test]
    fn recorded_runs_list_newest_first_with_their_outcomes() {
        let runs = merge_runs(&[record(1, Some("finished")), record(5, None)], &[]);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].outcome, None);
        assert!(!runs[0].active, "an open run with no live session");
        assert_eq!(
            runs[1].outcome,
            Some(shared::api::ScheduledRunOutcome::Finished)
        );
        assert_eq!(runs[1].duration_secs, Some(60));
        assert_eq!(runs[1].turns, Some(1));
        assert!(runs[1].ended_at.is_some());
    }
}
