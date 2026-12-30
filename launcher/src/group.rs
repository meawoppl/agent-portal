//! Read working-group overviews and update the calling session’s lane.

mod browse;

use anyhow::{Context, Result};
use shared::api::GroupStatusRequest;

#[derive(Debug, clap::Subcommand)]
pub enum GroupCommand {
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
        GroupCommand::Status { line, clear } => (line, clear),
    };
    let request = GroupStatusRequest {
        line: if clear { None } else { line },
    };

    let client = reqwest::Client::new();
    let (base, token) = crate::message::api_base()?;
    let session_id = crate::message::current_session_id(&client, &base, &token)
        .await
        .context("could not determine the calling session for `agent-portal group`")?;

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
    Ok(())
}
