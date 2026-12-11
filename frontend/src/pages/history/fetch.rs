//! Fetch helpers for the `/api/history` endpoints (cookie-authenticated,
//! same-origin).

use shared::api::HistoryMessageLine;
use wasm_bindgen::JsCast;

/// Error surfaced by every fetch, rendered inline by the calling component.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchError {
    /// Transport failure (offline, connection refused).
    Network(String),
    /// Non-2xx HTTP status.
    Status(u16),
    /// 2xx body that failed to decode into the expected shape.
    Decode(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Network(e) => write!(f, "network error: {e}"),
            FetchError::Status(401) => write!(f, "not signed in (401) — log in and retry"),
            FetchError::Status(404) => write!(f, "not found (404) — archived session missing"),
            FetchError::Status(s) => write!(f, "server returned HTTP {s}"),
            FetchError::Decode(e) => write!(f, "could not parse server response: {e}"),
        }
    }
}

/// `None` = in flight; `Some(Ok/Err)` = settled.
pub type Load<T> = Option<Result<T, FetchError>>;

/// GET a path and return the response, mapping transport failures and
/// rejecting non-2xx statuses so callers only decode success bodies.
async fn get(path: &str) -> Result<gloo_net::http::Response, FetchError> {
    let response = gloo_net::http::Request::get(path)
        .send()
        .await
        .map_err(|e| FetchError::Network(e.to_string()))?;
    if !response.ok() {
        return Err(FetchError::Status(response.status()));
    }
    Ok(response)
}

/// GET a path and decode a JSON body into `T`.
pub async fn fetch_json<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, FetchError> {
    get(path)
        .await?
        .json::<T>()
        .await
        .map_err(|e| FetchError::Decode(e.to_string()))
}

/// Publish the first complete records immediately. Double the preview interval
/// as the transcript grows to bound the cost of regrouping prior messages.
pub async fn fetch_messages(
    user: &str,
    session: &str,
    mut preview: impl FnMut(&[HistoryMessageLine]),
) -> Result<Vec<HistoryMessageLine>, FetchError> {
    let path = format!("/api/history/sessions/{user}/{session}/messages");
    let response = get(&path).await?;
    let stream = response
        .body()
        .ok_or_else(|| FetchError::Decode("Missing response body".into()))?;
    let reader = crate::portal_client::ResponseReader(stream.get_reader().unchecked_into());
    let mut lines = Vec::new();
    let mut partial = Vec::new();
    let mut next_preview = 1;
    loop {
        let item = wasm_bindgen_futures::JsFuture::from(reader.0.read())
            .await
            .map_err(|_| FetchError::Network("Transcript stream interrupted".into()))?;
        let field = |name: &str| {
            js_sys::Reflect::get(&item, &name.into())
                .map_err(|_| FetchError::Decode("Invalid stream chunk".into()))
        };
        if field("done")?.as_bool() == Some(true) {
            if let Ok(line) = serde_json::from_slice(&partial) {
                lines.push(line);
            }
            return Ok(lines);
        }
        let bytes = js_sys::Uint8Array::new(&field("value")?).to_vec();
        for fragment in bytes.split_inclusive(|b| *b == b'\n') {
            partial.extend_from_slice(fragment);
            if fragment.ends_with(b"\n") {
                if let Ok(line) = serde_json::from_slice(&partial) {
                    lines.push(line);
                }
                partial.clear();
            }
        }
        if lines.len() >= next_preview {
            preview(&lines);
            next_preview = lines.len().saturating_mul(2);
        }
    }
}
