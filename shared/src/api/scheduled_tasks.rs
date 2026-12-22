//! Scheduled-task API request/response types.

use serde::{Deserialize, Serialize};

/// How a scheduled run ended. The launcher reports it on
/// `LauncherToServer::ScheduledRunCompleted`; an exit code alone can't tell a
/// finished run from one killed at `max_runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledRunOutcome {
    /// The task's turn completed and the run ended on its own.
    Finished,
    MissingReport,
    /// The run was ended at its `max_runtime` cap.
    TimedOut,
    /// The agent reported an error (auth failure, rate limit, failed turn).
    Errored,
    /// The agent process exited unexpectedly.
    Crashed,
    /// A user stopped the run.
    Cancelled,
    /// The backend could not attribute the ending. Recorded for launchers
    /// that report no outcome; a launcher never sends it.
    Unknown,
}

impl ScheduledRunOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::MissingReport => "missing_report",
            Self::TimedOut => "timed_out",
            Self::Errored => "errored",
            Self::Crashed => "crashed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for ScheduledRunOutcome {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        Ok(match s {
            "finished" => Self::Finished,
            "missing_report" => Self::MissingReport,
            "timed_out" => Self::TimedOut,
            "errored" => Self::Errored,
            "crashed" => Self::Crashed,
            "cancelled" => Self::Cancelled,
            "unknown" => Self::Unknown,
            _ => return Err(()),
        })
    }
}

/// Request to create a scheduled task
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateScheduledTaskRequest {
    #[serde(flatten)]
    pub fields: crate::endpoints::ScheduledTaskFields,
    pub hostname: String,
}

/// Request to update a scheduled task (all fields optional)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateScheduledTaskRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<crate::AgentType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<crate::WorktreeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runtime_minutes: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<crate::SessionMode>,
}

/// Info about a scheduled task (returned by list/create endpoints)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTaskInfo {
    pub id: uuid::Uuid,
    #[serde(flatten)]
    pub fields: crate::endpoints::ScheduledTaskFields,
    pub hostname: String,
    pub enabled: bool,
    pub last_session_id: Option<uuid::Uuid>,
    pub last_run_at: Option<String>,
    /// First expected cron slot missed since the last launch or task edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_fire_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Response listing scheduled tasks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTaskListResponse {
    pub tasks: Vec<ScheduledTaskInfo>,
}

/// One session a scheduled task launched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTaskRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<uuid::Uuid>,
    /// The run record survived removal of a fresh session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_removed: bool,
    pub session_id: uuid::Uuid,
    /// The run's owner, which addresses it in the history view.
    pub user_id: uuid::Uuid,
    /// UTC ISO-8601 timestamp.
    pub started_at: String,
    /// The agent is still connected.
    pub active: bool,
    /// The connected session has a pending tool approval.
    #[serde(default)]
    pub awaiting_permission: bool,
    /// The archive holds a transcript, so the history view can open it.
    pub archived: bool,
    /// When the run ended. Absent while it is open, and for sessions that
    /// started before runs were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    /// How the run ended. Absent while it is open or when no record exists;
    /// `Unknown` means it was recorded but could not be attributed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ScheduledRunOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_success: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_summary: Option<String>,
}

/// Response for `GET /api/scheduled-tasks/{id}/runs`, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTaskRunsResponse {
    pub runs: Vec<ScheduledTaskRun>,
}

/// One enabled scheduled-task firing in the Settings calendar window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTaskOccurrence {
    pub task_id: uuid::Uuid,
    pub task_name: String,
    pub hostname: String,
    pub agent_type: crate::AgentType,
    /// UTC ISO-8601 timestamp. The browser presents it in the viewer's timezone.
    pub scheduled_for: String,
}

/// Response for `GET /api/scheduled-tasks/upcoming`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpcomingScheduledTasksResponse {
    pub starts_at: String,
    pub ends_at: String,
    pub occurrences: Vec<ScheduledTaskOccurrence>,
    /// Cron expression and timezone, keyed by task to avoid repeating them on every firing.
    #[serde(default)]
    pub schedules: std::collections::BTreeMap<uuid::Uuid, (String, String)>,
    /// True when the safety ceiling was reached. The UI must disclose this.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledReportStatus {
    Success,
    Failure,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ScheduledReportRequest {
    pub run_id: uuid::Uuid,
    pub status: ScheduledReportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

pub const SCHEDULED_REPORT_SUMMARY_BYTES: usize = 4096;

pub fn scheduled_report_instructions(run: uuid::Uuid) -> String {
    format!(
        "Report the outcome as your final action. Run `agent-portal schedule report --run {run} --status success` if the task succeeded, or use `--status failure` if it failed or was blocked. For a durable summary, pipe a short plain-text result or error, plus any branch and PR URLs created, into that command with `--summary-stdin`. If you cannot use the shell or the command fails, write the summary in your visible reply and end it with exactly one of these lines (choose the correct outcome):\nPORTAL_SCHEDULE_REPORT {run} success\nPORTAL_SCHEDULE_REPORT {run} failure"
    )
}

/// User-selected access for one Portal session to one existing recurring task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleAccess {
    None,
    View,
    Edit,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduleSessionGrant {
    pub session_id: uuid::Uuid,
    pub access: ScheduleAccess,
}

/// Agent edits are operational fields of the granted task. Its launch host,
/// agent permissions and execution environment stay under owner control.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentScheduleEdit {
    pub name: Option<String>,
    pub cron_expression: Option<String>,
    pub timezone: Option<String>,
    pub prompt: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GrantedScheduledTask {
    pub access: ScheduleAccess,
    #[serde(flatten)]
    pub task: ScheduledTaskInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulePermissionCard {
    pub access: ScheduleAccess,
    pub status: String,
}
