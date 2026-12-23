//! Agent-originated attachments use the same connected proxy upload frames
//! and disk-commit receipt as browser attachments.
use super::session_access::verify_session_mutator;
use crate::auth::CurrentUserId;
use crate::{errors::AppError, AppState};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap},
    Json,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use shared::{
    protocol::{MAX_UPLOAD_TOTAL_CHUNKS, UPLOAD_CHUNK_SIZE},
    FileUploadChunkFields, FileUploadStartFields, ServerToProxy,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::Semaphore,
};

use uuid::Uuid;

static TRANSFERS: Semaphore = Semaphore::const_new(16);
const DEADLINE: Duration = Duration::from_secs(15 * 60);
#[derive(Deserialize)]
pub struct AttachmentQuery {
    filename: String,
}

pub async fn upload(
    State(state): State<Arc<AppState>>,
    Path(target): Path<Uuid>,
    Query(query): Query<AttachmentQuery>,
    headers: HeaderMap,
    CurrentUserId(user): CurrentUserId,
    body: Body,
) -> Result<Json<String>, AppError> {
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("application/octet-stream")
    {
        return Err(AppError::BadRequest("Expected application/octet-stream"));
    }
    state
        .with_db(move |conn| verify_session_mutator(conn, target, user).map(|_| ()))
        .await?;
    let manager = &state.session_manager;
    if !manager.is_proxy_connected(&target) {
        return Err(AppError::Conflict("Recipient is offline"));
    }
    let name = &query.filename;
    if name.is_empty()
        || name.len() > 180
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(AppError::BadRequest("Invalid attachment filename"));
    }
    let expected_digest = headers
        .get("x-portal-sha256")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(AppError::BadRequest("Expected attachment SHA-256"))?;
    let size: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or(AppError::BadRequest("Attachment requires Content-Length"))?;
    let chunks = size.div_ceil(UPLOAD_CHUNK_SIZE as u64).max(1);
    if size > u64::from(state.max_image_mb) * 1024 * 1024
        || chunks > u64::from(MAX_UPLOAD_TOTAL_CHUNKS)
    {
        return Err(AppError::PayloadTooLarge(
            "Attachment exceeds upload limit".into(),
        ));
    }
    let permit = TRANSFERS
        .try_acquire()
        .map_err(|_| AppError::ServiceUnavailable("Attachment uploads are busy"))?;
    // Anonymous temp file: a disconnected sender cannot leave a partial on
    // the recipient or a persistent blob in the Portal archive.
    let (mut file, digest) = tokio::time::timeout(DEADLINE, stage(body, size))
        .await
        .map_err(|_| AppError::GatewayTimeout("Attachment upload timed out"))??;
    state
        .with_db(move |conn| verify_session_mutator(conn, target, user).map(|_| ()))
        .await?;
    if !digest.eq_ignore_ascii_case(expected_digest) {
        return Err(AppError::BadRequest("Attachment checksum mismatch"));
    }
    let (sender, cancel) = manager
        .with_permission_proxy(&target, None, |p| (p.sender.clone(), p.cancel.clone()))
        .ok_or(AppError::Conflict("Recipient is offline"))?;
    let upload_id = Uuid::new_v4();
    let id = upload_id.to_string();
    let stored = shared::upload_notice::queued_upload_name(name, upload_id, 0);
    let stored_name = stored.clone();
    // Complete a started host upload even if the HTTP client disconnects.
    let relay = tokio::spawn(async move {
        let _permit = permit;
        let (_guard, receipt) = state
            .session_manager
            .wait_for_attachment(target, id.clone());
        let disconnected = |()| AppError::Conflict("Recipient disconnected during upload");
        let transfer = async {
            sender
                .send_paced(ServerToProxy::FileUploadStart(FileUploadStartFields {
                    sha256: Some(digest),
                    upload_id: id.clone(),
                    filename: stored_name,
                    content_type: "application/octet-stream".into(),
                    total_chunks: chunks as u32,
                    total_size: size,
                    disposition: shared::FileUploadDisposition::Workspace,
                }))
                .await
                .map_err(disconnected)?;
            let mut bytes = vec![0u8; UPLOAD_CHUNK_SIZE];
            let mut remaining = size;
            for chunk_index in 0..chunks as u32 {
                let n = remaining.min(UPLOAD_CHUNK_SIZE as u64) as usize;
                file.read_exact(&mut bytes[..n])
                    .await
                    .map_err(staging_error)?;
                sender
                    .send_paced(ServerToProxy::FileUploadChunk(FileUploadChunkFields {
                        upload_id: id.clone(),
                        chunk_index,
                        data: STANDARD.encode(&bytes[..n]),
                    }))
                    .await
                    .map_err(disconnected)?;
                remaining -= n as u64;
            }
            match receipt.await {
                Ok(true) => Ok(()),
                Ok(false) => Err(AppError::BadGateway(
                    "Recipient could not commit attachment",
                )),
                Err(_) => Err(disconnected(())),
            }
        };
        tokio::select! {
            _ = cancel.cancelled()=>Err(disconnected(())),
            r = tokio::time::timeout(DEADLINE,transfer)=>r.map_err(|_|AppError::GatewayTimeout("Recipient did not confirm attachment"))?
        }
    });
    relay
        .await
        .map_err(|_| AppError::BadGateway("Attachment relay stopped"))??;
    Ok(Json(stored))
}

fn staging_error(_: std::io::Error) -> AppError {
    AppError::ServiceUnavailable("Attachment staging I/O failed")
}

async fn stage(body: Body, size: u64) -> Result<(File, String), AppError> {
    let mut file = File::from_std(tempfile::tempfile().map_err(staging_error)?);
    let mut digest = Sha256::new();
    let mut remaining = size;
    let mut stream = body.into_data_stream();
    while let Some(part) = stream.next().await {
        let bytes = part.map_err(|_| AppError::BadRequest("Attachment upload interrupted"))?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or(AppError::BadRequest("Attachment exceeds declared size"))?;
        file.write_all(&bytes).await.map_err(staging_error)?;
        digest.update(&bytes);
    }
    if remaining != 0 {
        return Err(AppError::BadRequest("Incomplete attachment"));
    }
    file.rewind().await.map_err(staging_error)?;
    Ok((file, format!("{:x}", digest.finalize())))
}
