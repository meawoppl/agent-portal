//! One-shot cheap-model calls for working-group card summaries
//! (`ServerToLauncher::Summarize`).
//!
//! Runs `claude -p` with no tools, no MCP servers and no project or user
//! settings, from an empty directory, so the call can only read its prompt
//! and write text. It uses this host's existing `claude` login.

use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// How long one call may run.
const SUMMARIZE_TIMEOUT: Duration = Duration::from_secs(90);
/// Most output kept; the backend trims further.
const MAX_OUTPUT_CHARS: usize = 4000;

pub async fn run(model: &str, prompt: &str) -> Result<String, String> {
    let model = shared::api::validate_summarizer_model(model)
        .map_err(str::to_string)?
        .ok_or("no summarizer model given")?;
    let claude = which::which("claude").map_err(|_| "claude is not installed on this host")?;
    let dir = std::env::temp_dir().join("agent-portal-summarize");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

    let mut child = tokio::process::Command::new(claude)
        .args([
            "-p",
            "--model",
            &model,
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "project",
            "--no-session-persistence",
            "--output-format",
            "text",
        ])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("start claude: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(prompt.as_bytes())
            .await
            .map_err(|e| format!("write prompt: {e}"))?;
    }
    let output = tokio::time::timeout(SUMMARIZE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "summarizer timed out".to_string())?
        .map_err(|e| format!("wait for claude: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.trim().chars().rev().take(300).collect();
        return Err(format!(
            "claude exited with {}: {}",
            output.status,
            tail.chars().rev().collect::<String>()
        ));
    }
    let text: String = String::from_utf8_lossy(&output.stdout)
        .trim()
        .chars()
        .take(MAX_OUTPUT_CHARS)
        .collect();
    if text.is_empty() {
        return Err("summarizer returned nothing".into());
    }
    Ok(text)
}
