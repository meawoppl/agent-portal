//! Control-plane contracts for isolated shared computers.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostOwner {
    User { id: Uuid },
    Organization { id: Uuid },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAudience {
    #[default]
    Private,
    Selected,
    Organization,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRole {
    Owner,
    Manager,
    Member,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostGrantRole {
    Manager,
    Member,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAccessSource {
    Owner,
    OrganizationAdmin,
    DirectGrant,
    OrganizationAudience,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunningSessions {
    KeepRunning,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostLaunchBlock {
    Offline,
    Draining,
    AtCapacity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHostInfo {
    pub id: Uuid,
    pub name: String,
    pub owner: HostOwner,
    pub owner_display: String,
    pub audience: HostAudience,
    pub role: HostRole,
    pub access_source: HostAccessSource,
    pub online: bool,
    pub running: u32,
    pub observed_running: Option<u32>,
    pub controller_version: Option<String>,
    pub max_sessions: u32,
    pub draining: bool,
    pub can_launch: bool,
    pub can_manage_access: bool,
    pub can_control: bool,
    pub ineligible_reason: Option<HostLaunchBlock>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPrincipal {
    pub id: Uuid,
    pub display: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGrantInfo {
    pub principal: HostPrincipal,
    pub role: HostGrantRole,
    pub running_sessions: u32,
    /// Effective access that would survive removal of this direct grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_access_source: Option<HostAccessSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHostAccess {
    pub host: SharedHostInfo,
    pub grants: Vec<HostGrantInfo>,
    pub inherited: Vec<HostInheritedAccess>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateSharedHost {
    pub name: String,
    pub owner: HostOwner,
    pub max_sessions: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct HostAudiencePreviewRequest {
    pub audience: HostAudience,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAudiencePreview {
    pub gained: Vec<HostPrincipal>,
    pub lost: Vec<HostPrincipal>,
    pub lost_running_sessions: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SetHostAudience {
    pub audience: HostAudience,
    pub on_revoke: RunningSessions,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SetHostGrant {
    pub role: HostGrantRole,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrantHostUser {
    pub email: String,
    pub role: HostGrantRole,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct RevokeHostGrant {
    pub on_revoke: RunningSessions,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct TransferSharedHost {
    pub to: HostOwner,
    pub on_revoke: RunningSessions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHostTransferOffer {
    pub offer_id: Uuid,
    pub host_id: Uuid,
    pub host_name: String,
    pub from: HostOwner,
    pub to: HostOwner,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct AcceptSharedHostTransfer {
    pub offer_id: Uuid,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SetHostCapacity {
    pub max_sessions: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SetHostDrain {
    pub draining: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HostEnrollment {
    pub code: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EnrollSharedHost {
    pub code: String,
    #[serde(default)]
    pub controller_version: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EnrolledSharedHost {
    pub host_id: Uuid,
    pub machine_token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOrganizationRole {
    Admin,
    Member,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostOrganizationMember {
    pub principal: HostPrincipal,
    pub role: HostOrganizationRole,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHostOrganization {
    pub id: Uuid,
    pub name: String,
    pub role: Option<HostOrganizationRole>,
    pub can_manage_members: bool,
    pub members: Vec<HostOrganizationMember>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInheritedAccess {
    pub principal: HostPrincipal,
    pub source: HostAccessSource,
    pub running_sessions: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHostSessionInfo {
    pub session_id: Uuid,
    pub started_by: HostPrincipal,
    pub started_at: chrono::NaiveDateTime,
    pub agent_type: crate::AgentType,
    pub phase: String,
    pub failure_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SetHostOrganizationMember {
    pub role: HostOrganizationRole,
    pub on_revoke: RunningSessions,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct AcknowledgeHostRestart {
    pub generation: i64,
}
