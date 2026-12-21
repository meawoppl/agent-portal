use anyhow::{Context, Result};
use shared::api::{ScheduledReportRequest, ScheduledReportStatus, SCHEDULED_REPORT_SUMMARY_BYTES};
use std::io::Read;

#[derive(Debug, clap::Subcommand)]
pub enum ScheduleCommand {
    /// Ask the owner in chat to share one recurring task. The owner chooses the task.
    Request {
        /// Request permission to edit as well as view.
        #[arg(long)]
        edit: bool,
    },
    /// List recurring tasks the owner has shared with this session (JSON).
    List,
    /// View one recurring task shared with this session (JSON).
    View { task: uuid::Uuid },
    /// Edit one shared task using its UUID.
    Edit {
        task: uuid::Uuid,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        cron: Option<String>,
        #[arg(long)]
        timezone: Option<String>,
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        #[arg(long)]
        prompt_file: Option<std::path::PathBuf>,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: Option<bool>,
    },
    /// Record this scheduled run's final outcome.
    Report {
        #[arg(long)]
        run: uuid::Uuid,
        #[arg(long, value_enum)]
        status: Status,
        /// Read the run summary from standard input.
        #[arg(long)]
        summary_stdin: bool,
    },
}

#[derive(Clone, Debug, clap::ValueEnum)]
pub enum Status {
    Success,
    Failure,
}

pub async fn run(action: ScheduleCommand) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let base = std::env::var("PORTAL_SESSION_BACKEND").context("no Portal session backend")?;
    let base = shared::urls::ws_to_http(&base);
    let base = base.trim_end_matches('/');
    let token =
        std::env::var("PORTAL_SESSION_TOKEN").context("no bound Portal session credential")?;
    let session: uuid::Uuid = std::env::var("PORTAL_SESSION_ID")
        .context("no Portal session ID")?
        .parse()?;
    let tasks = format!("{base}/api/agent/sessions/{session}/scheduled-tasks");
    let (run, status, summary_stdin) = match action {
        ScheduleCommand::Report {
            run,
            status,
            summary_stdin,
        } => (run, status, summary_stdin),
        ScheduleCommand::Request { edit } => {
            return show_response(
                client
                    .post(format!(
                        "{base}/api/agent/sessions/{session}/schedule-access-requests"
                    ))
                    .bearer_auth(&token)
                    .json(&if edit {
                        shared::api::ScheduleAccess::Edit
                    } else {
                        shared::api::ScheduleAccess::View
                    }),
            )
            .await
        }
        ScheduleCommand::List => return show_response(client.get(tasks).bearer_auth(&token)).await,
        ScheduleCommand::View { task } => {
            return show_response(client.get(format!("{tasks}/{task}")).bearer_auth(&token)).await
        }
        ScheduleCommand::Edit {
            task,
            name,
            cron,
            timezone,
            prompt,
            prompt_file,
            enabled,
        } => {
            let prompt = match prompt_file {
                Some(path) => {
                    Some(std::fs::read_to_string(path).context("could not read prompt file")?)
                }
                None => prompt,
            };
            anyhow::ensure!(
                name.is_some()
                    || cron.is_some()
                    || timezone.is_some()
                    || prompt.is_some()
                    || enabled.is_some(),
                "supply at least one change"
            );
            let patch = shared::api::AgentScheduleEdit {
                name,
                cron_expression: cron,
                timezone,
                prompt,
                enabled,
            };
            return show_response(
                client
                    .patch(format!("{tasks}/{task}"))
                    .bearer_auth(&token)
                    .json(&patch),
            )
            .await;
        }
    };
    let summary = if summary_stdin {
        let mut text = String::new();
        std::io::stdin()
            .lock()
            .take((SCHEDULED_REPORT_SUMMARY_BYTES + 1) as u64)
            .read_to_string(&mut text)
            .context("could not read a UTF-8 summary from stdin")?;
        anyhow::ensure!(
            text.len() <= SCHEDULED_REPORT_SUMMARY_BYTES,
            "run summary exceeds {SCHEDULED_REPORT_SUMMARY_BYTES} bytes"
        );
        Some(text)
    } else {
        None
    };
    let request = ScheduledReportRequest {
        run_id: run,
        summary,
        status: match status {
            Status::Success => ScheduledReportStatus::Success,
            Status::Failure => ScheduledReportStatus::Failure,
        },
    };
    let response = client
        .post(format!(
            "{base}/api/agent/sessions/{session}/scheduled-report"
        ))
        .bearer_auth(&token)
        .json(&request)
        .send()
        .await
        .context("could not submit scheduled run report")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(crate::message::backend_http_error(status, &body));
    }
    println!("Scheduled run report recorded.");
    Ok(())
}

async fn show_response(request: reqwest::RequestBuilder) -> Result<()> {
    let response = request.send().await.context("schedule request failed")?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(crate::message::backend_http_error(status, &body));
    }
    println!("{body}");
    Ok(())
}
