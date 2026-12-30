//! Read working-group overviews and update the calling session’s lane.

mod browse;

use anyhow::{Context, Result};
use shared::api::GroupStatusRequest;

#[derive(Debug, clap::Subcommand)]
pub enum GroupCommand {
    /// List workers in your group waiting for the user to approve a prompt (lead only).
    Blockers,
    /// List accessible projects, their IDs, and their goals.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show a project's members and timestamped activity. Defaults to your own group.
    Show {
        /// Exact group name or UUID.
        group: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Set the one-line status shown at the top of this session's lane.
    ///
    /// Keep it short: only the first line is kept, cut to 80 characters.
    Status {
        /// What this session is doing now, e.g. "Migrating auth, 3/7 files".
        #[arg(required_unless_present = "clear")]
        line: Option<String>,
        /// Remove the status line.
        #[arg(long, conflicts_with = "line")]
        clear: bool,
    },
}

pub async fn run(action: GroupCommand) -> Result<()> {
    let (line, clear) = match action {
        GroupCommand::List { json } => return browse::list(json).await,
        GroupCommand::Show { group, json } => return browse::show(group.as_deref(), json).await,
        GroupCommand::Blockers => return show_blockers().await,
        GroupCommand::Status { line, clear } => (line, clear),
    };
    let client = reqwest::Client::new();
    let (base, token) = crate::message::api_base()?;
    let session_id = crate::message::current_session_id(&client, &base, &token)
        .await
        .context("could not determine the calling session for `agent-portal group`")?;

    let request = GroupStatusRequest {
        line: if clear { None } else { line },
    };
    let resp = client
        .post(format!(
            "{base}/api/agent/sessions/{session_id}/group-status"
        ))
        .bearer_auth(&token)
        .json(&request)
        .send()
        .await
        .context("request to backend failed")?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(crate::message::backend_http_error(status, &body));
    }
    if status != reqwest::StatusCode::NO_CONTENT {
        print_blockers(resp.json().await?);
    }
    Ok(())
}

fn print_blockers(workers: Vec<shared::api::GroupBlocker>) {
    for worker in workers {
        println!(
            "{}  {}  Waiting for user approval",
            worker.session_id, worker.session_name
        );
    }
}

async fn show_blockers() -> Result<()> {
    let client = reqwest::Client::new();
    let (base, token) = crate::message::api_base()?;
    let session_id = crate::message::current_session_id(&client, &base, &token)
        .await
        .context("could not determine the calling session for `agent-portal group`")?;

    let response = client
        .get(format!(
            "{base}/api/agent/sessions/{session_id}/group-blockers"
        ))
        .bearer_auth(&token)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(crate::message::backend_http_error(
            response.status(),
            &response.text().await.unwrap_or_default(),
        ));
    }
    let workers = response.json::<Vec<shared::api::GroupBlocker>>().await?;
    if workers.is_empty() {
        println!("No workers are waiting for user approval.");
    }
    print_blockers(workers);
    Ok(())
}
