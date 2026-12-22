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
pub use shared::api::shared_hosts::{AcknowledgeHostRestart, EnrollSharedHost, EnrolledSharedHost};
pub use shared::api::{
    SharedWorkerClaim, SharedWorkerCredential, SharedWorkerPhase, SharedWorkerReconcile,
    SharedWorkerSnapshot, SharedWorkerSpec, SharedWorkerStatus,
};
use uuid::Uuid;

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
        .user_agent(user_agent())
        .build()
        .context("building HTTP client")
}

/// The release version Portal records for this controller.
fn controller_version() -> &'static str {
    crate::BUILD_INFO.version
}

fn user_agent() -> String {
    format!("agent-portal-controller/{}", controller_version())
}

fn enroll_request(code: &str) -> EnrollSharedHost {
    EnrollSharedHost {
        code: code.to_owned(),
        controller_version: Some(controller_version().to_owned()),
    }
}

fn reconcile_request(running: u32) -> SharedWorkerReconcile {
    SharedWorkerReconcile {
        controller_version: controller_version().to_owned(),
        running,
    }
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
        .json(&enroll_request(code))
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
        let body = reconcile_request(running);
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

    /// Portal records the release version (the published image tag), not
    /// the Cargo.toml package version, at enrollment, on every reconcile and
    /// in the User-Agent.
    #[test]
    fn portal_sees_the_release_version_not_the_package_version() {
        let release = env!("PORTAL_VERSION");
        assert_eq!(controller_version(), release);
        assert_eq!(reconcile_request(2).controller_version, release);
        assert_eq!(
            enroll_request("code").controller_version.as_deref(),
            Some(release)
        );
        assert_eq!(user_agent(), format!("agent-portal-controller/{release}"));
        // The release patch is the commit count; a build without git, or
        // from a shallow clone, falls back to the package placeholder.
        let shallow = std::process::Command::new("git")
            .args(["rev-parse", "--is-shallow-repository"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "true");
        if crate::BUILD_INFO.git_hash != "unknown" && !shallow {
            assert_ne!(
                release,
                env!("CARGO_PKG_VERSION"),
                "built from git, so the reported version must be the release, not the package"
            );
        }
    }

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
            json!({"generation": 1, "status": "running", "reason": null, "exit_code": null})
        );
    }

    #[test]
    fn stale_and_forbidden_are_refusals() {
        assert_eq!(refusal(StatusCode::CONFLICT), Some(Refusal::Stale));
        assert_eq!(refusal(StatusCode::FORBIDDEN), Some(Refusal::Forbidden));
        assert_eq!(refusal(StatusCode::INTERNAL_SERVER_ERROR), None);
    }
}
