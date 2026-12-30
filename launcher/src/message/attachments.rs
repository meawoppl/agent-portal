use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use shared::upload_notice::UploadedFile;
use std::path::Path;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use uuid::Uuid;

pub(super) async fn upload(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    target: Uuid,
    path: &Path,
) -> Result<UploadedFile> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("attachment needs a UTF-8 filename")?;
    let mut file = File::open(path)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        bail!("attachment must be a regular file: {}", path.display());
    }
    let size = metadata.len();
    let mut hash = Sha256::new();
    let mut buf = vec![0; shared::protocol::UPLOAD_CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    file.rewind().await?;
    let digest = format!("{:x}", hash.finalize());
    let response = client
        .post(format!("{base}/api/agent/sessions/{target}/attachments"))
        .bearer_auth(token)
        .query(&[("filename", name)])
        .header("x-portal-sha256", digest)
        .header(reqwest::header::CONTENT_LENGTH, size)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(reqwest::Body::from(file))
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        return Err(anyhow!(
            "attachment {name} failed ({status}): {}",
            response.text().await.unwrap_or_default()
        ));
    }
    let stored_as: String = response
        .json()
        .await
        .context("invalid attachment receipt")?;
    Ok(UploadedFile {
        name: name.to_owned(),
        size,
        stored_as: Some(stored_as),
    })
}
