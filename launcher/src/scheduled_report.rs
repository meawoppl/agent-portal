use anyhow::{Context, Result};
use shared::api::{ScheduledReportRequest, ScheduledReportStatus};

#[derive(Debug, clap::Subcommand)]
pub enum ScheduleCommand {
    /// Record this scheduled run's final outcome.
    Report {
        #[arg(long)]
        run: uuid::Uuid,
        #[arg(long, value_enum)]
        status: Status,
    },
}

#[derive(Clone, Debug, clap::ValueEnum)]
pub enum Status {
    Success,
    Failure,
}

pub async fn run(action: ScheduleCommand) -> Result<()> {
    let ScheduleCommand::Report { run, status } = action;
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
    let request = ScheduledReportRequest {
        run_id: run,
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
