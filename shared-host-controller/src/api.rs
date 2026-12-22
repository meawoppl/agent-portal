//! The Portal shared-host control API, as the controller uses it.
//!
//! Endpoints (machine bearer = the host's `ap_machine_` credential):
//! - `POST /api/shared-hosts/enroll`: one-time code → host id + credential.
//! - `POST /api/shared-hosts/{host}/reconcile`: report what runs, get the
//!   host's desired workers plus its drain flag and session limit.
//! - `POST /api/shared-hosts/{host}/workers/{session}/claim`: a
//!   session-scoped proxy credential for the current generation.
//! - `POST /api/shared-hosts/{host}/workers/{session}/status`: lifecycle.
//!
//! A stale generation answers 409 and an inactive grant 403; both mean
//! "drop this action", and the next snapshot says what to do instead.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Reconcile request: what this controller observes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedWorkerReconcile {
    pub controller_version: String,
    pub running: u32,
}

/// Reconcile response: the host's policy and every session assigned to it.
/// A session missing from `workers` must not run here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedWorkerSnapshot {
    pub draining: bool,
    pub max_sessions: i32,
    pub workers: Vec<SharedWorkerSpec>,
    /// Bumped by an owner or manager to ask the controller to reinitialize.
    /// Acknowledged once done; workers are not touched.
    #[serde(default)]
    pub restart_generation: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorkerSpec {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub generation: i64,
    pub agent_type: shared::AgentType,
    pub desired_running: bool,
    pub resume: bool,
    pub session_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedWorkerClaim {
    pub generation: i64,
    /// The candidate the controller stored for this generation. Re-sending
    /// it is idempotent; a different token for the same generation is 409.
    pub auth_token: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SharedWorkerCredential {
    pub auth_token: String,
    /// RFC 3339 UTC. Portal replaces the worker with a new generation
    /// before this.
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcknowledgeHostRestart {
    pub generation: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedWorkerPhase {
    Pending,
    Running,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorkerStatus {
    pub generation: i64,
    pub status: SharedWorkerPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollSharedHost {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_version: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EnrolledSharedHost {
    pub host_id: Uuid,
    pub machine_token: String,
}

/// Outcome of a per-session call Portal may refuse.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// 409: the generation is no longer current.
    Stale,
    /// 403: the session's launch grant is no longer active.
    Forbidden,
}

/// Portal client for one enrolled host.
pub struct PortalClient {
    http: reqwest::Client,
    base: String,
    host_id: Uuid,
    machine_token: String,
}

pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!(
            "agent-portal-controller/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .context("building HTTP client")
}

/// Exchange a one-time enrollment code. 401 means the code is invalid,
/// expired or used.
pub async fn enroll(
    http: &reqwest::Client,
    backend_url: &str,
    code: &str,
) -> Result<EnrolledSharedHost> {
    let url = format!(
        "{}/api/shared-hosts/enroll",
        backend_url.trim_end_matches('/')
    );
    let response = http
        .post(url)
        .json(&EnrollSharedHost {
            code: code.to_owned(),
            controller_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        })
        .send()
        .await
        .context("enrollment request")?;
    if response.status() == StatusCode::UNAUTHORIZED {
        bail!("enrollment code is invalid, expired or already used");
    }
    let response = response.error_for_status().context("enrollment")?;
    response.json().await.context("enrollment response")
}

impl PortalClient {
    pub fn new(
        http: reqwest::Client,
        backend_url: &str,
        host_id: Uuid,
        machine_token: String,
    ) -> Self {
        Self {
            http,
            base: backend_url.trim_end_matches('/').to_owned(),
            host_id,
            machine_token,
        }
    }

    fn url(&self, tail: &str) -> String {
        format!("{}/api/shared-hosts/{}/{tail}", self.base, self.host_id)
    }

    pub async fn reconcile(&self, running: u32) -> Result<SharedWorkerSnapshot> {
        let body = SharedWorkerReconcile {
            controller_version: env!("CARGO_PKG_VERSION").to_owned(),
            running,
        };
        let response = self
            .http
            .post(self.url("reconcile"))
            .bearer_auth(&self.machine_token)
            .json(&body)
            .send()
            .await
            .context("reconcile request")?
            .error_for_status()
            .context("reconcile")?;
        response.json().await.context("reconcile response")
    }

    pub async fn claim(
        &self,
        session_id: Uuid,
        generation: i64,
        auth_token: &str,
    ) -> Result<std::result::Result<SharedWorkerCredential, Refusal>> {
        let response = self
            .http
            .post(self.url(&format!("workers/{session_id}/claim")))
            .bearer_auth(&self.machine_token)
            .json(&SharedWorkerClaim {
                generation,
                auth_token: auth_token.to_owned(),
            })
            .send()
            .await
            .context("claim request")?;
        if let Some(refusal) = refusal(response.status()) {
            return Ok(Err(refusal));
        }
        let response = response.error_for_status().context("claim")?;
        Ok(Ok(response.json().await.context("claim response")?))
    }

    /// Acknowledge a reinitialization. A repeat of the current generation is
    /// success; an older one is [`Refusal::Stale`].
    pub async fn acknowledge_restart(
        &self,
        generation: i64,
    ) -> Result<std::result::Result<(), Refusal>> {
        let response = self
            .http
            .post(self.url("restart/ack"))
            .bearer_auth(&self.machine_token)
            .json(&AcknowledgeHostRestart { generation })
            .send()
            .await
            .context("restart acknowledgement")?;
        if let Some(refusal) = refusal(response.status()) {
            return Ok(Err(refusal));
        }
        response
            .error_for_status()
            .context("restart acknowledgement")?;
        Ok(Ok(()))
    }

    pub async fn status(
        &self,
        session_id: Uuid,
        status: &SharedWorkerStatus,
    ) -> Result<std::result::Result<(), Refusal>> {
        let response = self
            .http
            .post(self.url(&format!("workers/{session_id}/status")))
            .bearer_auth(&self.machine_token)
            .json(status)
            .send()
            .await
            .context("status request")?;
        if let Some(refusal) = refusal(response.status()) {
            return Ok(Err(refusal));
        }
        response.error_for_status().context("status")?;
        Ok(Ok(()))
    }
}

fn refusal(status: StatusCode) -> Option<Refusal> {
    match status {
        StatusCode::CONFLICT => Some(Refusal::Stale),
        StatusCode::FORBIDDEN => Some(Refusal::Forbidden),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The wire shapes agreed with the dispatch owner.
    #[test]
    fn snapshot_and_status_wire_shapes() {
        let snapshot: SharedWorkerSnapshot = serde_json::from_value(json!({
            "draining": false, "max_sessions": 3,
            "workers": [{
                "session_id": "00000000-0000-0000-0000-000000000001",
                "user_id": "00000000-0000-0000-0000-000000000002",
                "generation": 4, "agent_type": "codex",
                "desired_running": true, "resume": true, "session_name": "fix tests"
            }]
        }))
        .unwrap();
        assert_eq!(snapshot.workers[0].agent_type, shared::AgentType::Codex);
        assert_eq!(
            serde_json::to_value(SharedWorkerStatus {
                generation: 4,
                status: SharedWorkerPhase::Failed,
                reason: Some("OOMKilled".into()),
                exit_code: Some(137),
            })
            .unwrap(),
            json!({"generation": 4, "status": "failed", "reason": "OOMKilled", "exit_code": 137})
        );
        assert_eq!(
            serde_json::to_value(SharedWorkerStatus {
                generation: 1,
                status: SharedWorkerPhase::Running,
                reason: None,
                exit_code: None,
            })
            .unwrap(),
            json!({"generation": 1, "status": "running"})
        );
    }

    #[test]
    fn stale_and_forbidden_are_refusals() {
        assert_eq!(refusal(StatusCode::CONFLICT), Some(Refusal::Stale));
        assert_eq!(refusal(StatusCode::FORBIDDEN), Some(Refusal::Forbidden));
        assert_eq!(refusal(StatusCode::INTERNAL_SERVER_ERROR), None);
    }
}
