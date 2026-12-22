//! Reconciliation protocol for cluster controllers. Credentials are confined to authenticated claims.
use crate::AgentType;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize)]
pub struct SharedWorkerReconcile {
    pub controller_version: String,
    pub running: u32,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedWorkerSnapshot {
    pub draining: bool,
    pub max_sessions: i32,
    pub workers: Vec<SharedWorkerSpec>,
    pub restart_generation: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorkerSpec {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub generation: i64,
    pub agent_type: AgentType,
    pub desired_running: bool,
    pub resume: bool,
    pub session_name: String,
}
#[derive(Serialize, Deserialize)]
pub struct SharedWorkerClaim {
    pub generation: i64,
    pub auth_token: String,
}
#[derive(Serialize, Deserialize)]
pub struct SharedWorkerCredential {
    pub auth_token: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    pub reason: Option<String>,
    pub exit_code: Option<i32>,
}
