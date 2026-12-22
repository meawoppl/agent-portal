//! Typed calls to the shared computer control plane (`/api/shared-hosts`).
//! Every call returns the server's error message on failure, ready to show.

use gloo_net::http::{Request, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::Serialize;
use shared::api::shared_hosts::{
    AcceptSharedHostTransfer, CreateSharedHost, GrantHostUser, HostAudiencePreview,
    HostAudiencePreviewRequest, HostEnrollment, HostGrantInfo, HostGrantRole, RunningSessions,
    SetHostAudience, SetHostCapacity, SetHostDrain, SetHostGrant, SharedHostAccess, SharedHostInfo,
    SharedHostOrganization, SharedHostSessionInfo, SharedHostTransferOffer, TransferSharedHost,
};
use uuid::Uuid;

use crate::utils;

const ROOT: &str = "/api/shared-hosts";

fn host_path(id: Uuid, rest: &str) -> String {
    utils::api_url(&format!("{ROOT}/{id}{rest}"))
}

async fn decode<T: DeserializeOwned>(sent: Result<Response, gloo_net::Error>) -> Result<T, String> {
    let resp = checked(sent).await?;
    resp.json::<T>().await.map_err(|e| e.to_string())
}

async fn checked(sent: Result<Response, gloo_net::Error>) -> Result<Response, String> {
    match sent {
        Ok(resp) if resp.ok() => Ok(resp),
        Ok(resp) => Err(utils::error_body(resp).await),
        Err(e) => Err(e.to_string()),
    }
}

async fn send<T: DeserializeOwned>(
    builder: RequestBuilder,
    body: &impl Serialize,
) -> Result<T, String> {
    decode(utils::send_json(builder, body).await).await
}

async fn send_empty(builder: RequestBuilder, body: &impl Serialize) -> Result<(), String> {
    checked(utils::send_json(builder, body).await)
        .await
        .map(drop)
}

/// The shared computers the caller can see.
pub async fn list() -> Result<Vec<SharedHostInfo>, String> {
    decode(Request::get(&utils::api_url(ROOT)).send().await).await
}

pub async fn organization() -> Result<SharedHostOrganization, String> {
    decode(
        Request::get(&utils::api_url(&format!("{ROOT}/organization")))
            .send()
            .await,
    )
    .await
}

pub async fn create(body: &CreateSharedHost) -> Result<SharedHostInfo, String> {
    send(Request::post(&utils::api_url(ROOT)), body).await
}

pub async fn access(id: Uuid) -> Result<SharedHostAccess, String> {
    decode(Request::get(&host_path(id, "/access")).send().await).await
}

pub async fn preview_audience(
    id: Uuid,
    body: &HostAudiencePreviewRequest,
) -> Result<HostAudiencePreview, String> {
    send(Request::post(&host_path(id, "/audience/preview")), body).await
}

pub async fn set_audience(id: Uuid, body: SetHostAudience) -> Result<(), String> {
    send_empty(Request::put(&host_path(id, "/audience")), &body).await
}

pub async fn grant(id: Uuid, body: &GrantHostUser) -> Result<HostGrantInfo, String> {
    send(Request::put(&host_path(id, "/grants")), body).await
}

/// Change an existing grant's role.
pub async fn set_role(id: Uuid, user: Uuid, role: HostGrantRole) -> Result<(), String> {
    send_empty(
        Request::put(&host_path(id, &format!("/grants/{user}"))),
        &SetHostGrant { role },
    )
    .await
}

pub async fn revoke(id: Uuid, user: Uuid, on_revoke: RunningSessions) -> Result<(), String> {
    let mode = match on_revoke {
        RunningSessions::KeepRunning => "keep_running",
        RunningSessions::Stop => "stop",
    };
    checked(
        Request::delete(&host_path(id, &format!("/grants/{user}?on_revoke={mode}")))
            .send()
            .await,
    )
    .await
    .map(drop)
}

pub async fn transfer(id: Uuid, body: TransferSharedHost) -> Result<(), String> {
    send_empty(Request::post(&host_path(id, "/transfer")), &body).await
}

pub async fn set_capacity(id: Uuid, max_sessions: u32) -> Result<(), String> {
    send_empty(
        Request::put(&host_path(id, "/capacity")),
        &SetHostCapacity { max_sessions },
    )
    .await
}

pub async fn set_drain(id: Uuid, draining: bool) -> Result<(), String> {
    send_empty(
        Request::put(&host_path(id, "/drain")),
        &SetHostDrain { draining },
    )
    .await
}

pub async fn enrollment(id: Uuid) -> Result<HostEnrollment, String> {
    decode(Request::post(&host_path(id, "/enrollment")).send().await).await
}

/// Retire the machine's enrollment and credential; the server allows it only
/// once the computer is drained with nothing running.
pub async fn retire_enrollment(id: Uuid) -> Result<(), String> {
    checked(Request::delete(&host_path(id, "/enrollment")).send().await)
        .await
        .map(drop)
}

/// Fence the machine's Portal credential now, reachable or not.
pub async fn emergency_revoke(id: Uuid) -> Result<(), String> {
    checked(
        Request::post(&host_path(id, "/enrollment/revoke"))
            .send()
            .await,
    )
    .await
    .map(drop)
}

/// Queue a restart of the computer's controller.
pub async fn restart(id: Uuid) -> Result<(), String> {
    checked(Request::post(&host_path(id, "/restart")).send().await)
        .await
        .map(drop)
}

/// The sessions running or stopping on a computer; no transcripts.
pub async fn sessions(id: Uuid) -> Result<Vec<SharedHostSessionInfo>, String> {
    decode(Request::get(&host_path(id, "/sessions")).send().await).await
}

pub async fn stop_session(id: Uuid, session: Uuid) -> Result<(), String> {
    checked(
        Request::post(&host_path(id, &format!("/sessions/{session}/stop")))
            .send()
            .await,
    )
    .await
    .map(drop)
}

/// Transfer offers made to the caller.
pub async fn transfer_offers() -> Result<Vec<SharedHostTransferOffer>, String> {
    decode(
        Request::get(&utils::api_url(&format!("{ROOT}/transfers")))
            .send()
            .await,
    )
    .await
}

pub async fn accept_transfer(host: Uuid, offer_id: Uuid) -> Result<(), String> {
    send_empty(
        Request::post(&host_path(host, "/transfer/accept")),
        &AcceptSharedHostTransfer { offer_id },
    )
    .await
}
