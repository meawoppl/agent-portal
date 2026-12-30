//! Self-termination command for an agent session.
//!
//! There is deliberately no target argument: the session id is resolved from
//! the environment injected into this agent process, then the normal backend
//! close lifecycle archives the session when configured and removes it.

use anyhow::{Context, Result};

pub async fn run() -> Result<()> {
    let (base, token) = crate::message::api_base()?;
    let client = reqwest::Client::new();
    let session_id = crate::message::current_session_id(&client, &base, &token).await?;

    println!("Closing this portal session ({session_id})…");
    let response = client
        .delete(format!("{base}/api/sessions/{session_id}"))
        .bearer_auth(token)
        .send()
        .await
        .context("could not reach the portal backend")?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(crate::message::backend_http_error(status, &body));
    }

    println!("Session closed.");
    Ok(())
}
