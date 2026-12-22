//! `agent-portal worker`: run exactly one session, then exit.
//!
//! The entrypoint of a shared-host worker pod. A cluster controller claims a
//! session-scoped credential from Portal and starts one pod per session; the
//! pod runs this command with the session id, agent and a token file. It
//! uses the same in-process session task as the launcher daemon, but with no
//! launcher socket and no launcher identity: the proxy registers directly
//! with Portal, and the pod's exit tells the controller how it ended.
//!
//! The exit code and the termination message (`/dev/termination-log`, which
//! Kubernetes surfaces as the container's termination message) carry the
//! session's exit reason. SIGTERM stops the session gracefully.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use shared::SessionExitReason;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{info, warn};
use uuid::Uuid;

use crate::process_manager::{ProcessManager, SpawnParams};

/// How long a stopped session may take to wind down before the worker exits
/// anyway. Below the pod's termination grace period.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(clap::Args, Debug)]
pub struct WorkerArgs {
    /// The Portal session this worker runs.
    #[arg(long)]
    pub session_id: Uuid,
    /// Agent to run.
    #[arg(long, value_enum)]
    pub agent: WorkerAgent,
    /// Resume the existing session instead of starting it fresh.
    #[arg(long)]
    pub resume: bool,
    /// Display name. User-chosen, so it may start with '-'.
    #[arg(long, allow_hyphen_values = true)]
    pub session_name: Option<String>,
    /// Portal backend URL.
    #[arg(long, env = "PORTAL_BACKEND_URL")]
    pub backend_url: String,
    /// File holding the session-scoped credential.
    #[arg(long, default_value = "/var/run/portal/token")]
    pub token_file: PathBuf,
    /// Session working directory. Must be the home directory or inside it.
    #[arg(long, default_value = "/workspace")]
    pub workdir: String,
    /// Where to write the exit reason for the orchestrator.
    #[arg(long, default_value = "/dev/termination-log")]
    pub termination_log: PathBuf,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum WorkerAgent {
    Claude,
    Codex,
    Muse,
    Antigravity,
}

impl From<WorkerAgent> for shared::AgentType {
    fn from(agent: WorkerAgent) -> Self {
        match agent {
            WorkerAgent::Claude => Self::Claude,
            WorkerAgent::Codex => Self::Codex,
            WorkerAgent::Muse => Self::Muse,
            WorkerAgent::Antigravity => Self::Antigravity,
        }
    }
}

/// Run the session to completion; the result is the process exit code.
pub async fn run(args: WorkerArgs) -> Result<i32> {
    let token = read_token(&args.token_file)?;
    let (mut manager, mut exits) = ProcessManager::new(args.backend_url.clone(), 1);
    let session_id = manager
        .spawn(SpawnParams {
            plugin_selection: None,
            history_restore: None,
            auth_token: token,
            working_directory: args.workdir.clone(),
            session_name: args.session_name.clone(),
            claude_args: Vec::new(),
            agent_type: args.agent.into(),
            scheduled_task_id: None,
            resume_session_id: Some(args.session_id),
            resume: Some(args.resume),
            create_worktree: false,
            worktree_branch: None,
            scratch_worktree: false,
            fork_from_session_id: None,
            fork_point_turn_id: None,
        })
        .await
        .context("starting the session")?;
    info!(%session_id, agent = ?args.agent, resume = args.resume, "worker session started");

    let mut terminate = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    let exited = tokio::select! {
        exited = exits.recv() => exited,
        _ = terminate.recv() => {
            info!(%session_id, "SIGTERM: stopping the session");
            manager.stop(&session_id).await;
            match tokio::time::timeout(STOP_GRACE, exits.recv()).await {
                Ok(exited) => exited,
                Err(_) => {
                    warn!(%session_id, "session did not stop in time");
                    None
                }
            }
        }
    };

    let reason = exited.map_or(SessionExitReason::Stopped, |exited| exited.reason);
    if let Err(error) = std::fs::write(&args.termination_log, reason_label(reason)) {
        warn!("could not write the termination log: {error}");
    }
    info!(%session_id, ?reason, "worker session ended");
    Ok(exit_code(reason))
}

fn read_token(path: &Path) -> Result<String> {
    let token = std::fs::read_to_string(path)
        .with_context(|| format!("reading the session credential from {}", path.display()))?;
    let token = token.trim();
    anyhow::ensure!(!token.is_empty(), "the session credential file is empty");
    Ok(token.to_owned())
}

/// The process exit code for an exit reason. Zero means the session ended
/// normally (finished or stopped); each failure gets its own code so the
/// orchestrator can tell them apart even without the termination message.
pub fn exit_code(reason: SessionExitReason) -> i32 {
    match reason {
        SessionExitReason::Completed | SessionExitReason::Stopped => 0,
        SessionExitReason::Error => 1,
        SessionExitReason::CrashedEarly => 10,
        SessionExitReason::ResumeTargetMissing => 11,
        SessionExitReason::RegistrationRejected => 12,
    }
}

/// The termination message for an exit reason.
pub fn reason_label(reason: SessionExitReason) -> &'static str {
    match reason {
        SessionExitReason::Completed => "completed",
        SessionExitReason::Stopped => "stopped",
        SessionExitReason::Error => "error",
        SessionExitReason::CrashedEarly => "crashed_early",
        SessionExitReason::ResumeTargetMissing => "resume_target_missing",
        SessionExitReason::RegistrationRejected => "registration_rejected",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Normal endings exit zero; each failure has a distinct nonzero code
    /// and label.
    #[test]
    fn exit_reasons_map_to_distinct_codes() {
        let reasons = [
            SessionExitReason::Completed,
            SessionExitReason::Stopped,
            SessionExitReason::Error,
            SessionExitReason::CrashedEarly,
            SessionExitReason::ResumeTargetMissing,
            SessionExitReason::RegistrationRejected,
        ];
        assert_eq!(exit_code(reasons[0]), 0);
        assert_eq!(exit_code(reasons[1]), 0);
        let failures: std::collections::HashSet<_> =
            reasons[2..].iter().map(|r| exit_code(*r)).collect();
        assert_eq!(failures.len(), 4);
        assert!(!failures.contains(&0));
        let labels: std::collections::HashSet<_> =
            reasons.iter().map(|r| reason_label(*r)).collect();
        assert_eq!(labels.len(), reasons.len());
    }

    /// The credential file is trimmed and must not be empty.
    #[test]
    fn token_file_is_trimmed_and_required() {
        let dir = std::env::temp_dir().join(format!("worker-token-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(&path, "abc\n").unwrap();
        assert_eq!(read_token(&path).unwrap(), "abc");
        std::fs::write(&path, " \n").unwrap();
        assert!(read_token(&path).is_err());
        assert!(read_token(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
