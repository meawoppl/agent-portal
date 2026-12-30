pub(crate) mod browser_redaction;
mod claude_cost;
use tracing::Instrument;
mod continuations;
pub mod launcher_socket;
mod member_status;
mod message_handlers;
mod permissions;
mod proxy_socket;
pub(crate) mod registration;
mod replay;
mod scheduled_report;
mod session_manager;
mod tunnel_socket;
mod tunnel_ticket;
mod turn_metrics;
mod uploads;
mod web_client_socket;

pub use session_manager::{
    conn_channel, ConnReceiver, ConnSender, DataPlaneConnection, DataPlaneSender, ForwardHealth,
    LauncherConnection, ProxySender, SessionId, SessionManager, TunnelError, TunnelIn,
    WebClientSender, DATA_PLANE_CHANNEL_CAPACITY, LAUNCHER_CHANNEL_CAPACITY,
    LAUNCHER_LIVENESS_DEADLINE_SECS, LIVENESS_SWEEP_INTERVAL_SECS, PROGRESS_BAR_TTL,
    PROXY_CHANNEL_CAPACITY, PROXY_LIVENESS_DEADLINE_SECS, WEB_CLIENT_CHANNEL_CAPACITY,
};
pub(crate) use session_manager::{
    CompactionGate, CompactionPhase, EnqueueInput, LauncherRpcError, LauncherRpcKind, StoredInput,
};

/// Hand off CPU-heavy work or legacy callers with borrowed state.
/// Socket database work instead uses `DbPool::run_db_work` for admission.
pub(crate) fn run_blocking<R>(work: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

#[cfg(test)]
mod run_blocking_tests {
    use std::time::{Duration, Instant};

    /// How long the second task takes to finish while the first one blocks
    /// for 600 ms, on a runtime with a single worker thread.
    fn other_task_latency(use_run_blocking: bool) -> Duration {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let started = Instant::now();
            let blocker = tokio::spawn(async move {
                let wait = || std::thread::sleep(Duration::from_millis(600));
                if use_run_blocking {
                    super::run_blocking(wait);
                } else {
                    wait();
                }
            });
            // Let the blocker occupy the only worker first.
            tokio::task::yield_now().await;
            let other = tokio::spawn(async move { started.elapsed() });
            let latency = other.await.unwrap();
            blocker.await.unwrap();
            latency
        })
    }

    #[test]
    fn other_tasks_keep_running_while_one_blocks() {
        assert!(other_task_latency(true) < Duration::from_millis(300));
    }

    /// Guards the test above: the same setup without `run_blocking` stalls,
    /// so the fast path really is the hand-off and not scheduling luck.
    #[test]
    fn inline_blocking_stalls_the_only_worker() {
        assert!(other_task_latency(false) >= Duration::from_millis(500));
    }

    #[test]
    fn current_thread_runtime_runs_inline() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(async { super::run_blocking(|| 7) }), 7);
        assert_eq!(super::run_blocking(|| 8), 8, "outside any runtime");
    }
}

#[cfg(test)]
#[test]
fn database_socket_dispatch_uses_bounded_workers() {
    for (name, source) in [
        ("proxy", include_str!("proxy_socket.rs")),
        ("launcher", include_str!("launcher_socket.rs")),
        ("browser", include_str!("web_client_socket.rs")),
        ("browser redaction", include_str!("browser_redaction.rs")),
        ("history replay", include_str!("replay.rs")),
    ] {
        assert!(
            source.contains(".run_db_work("),
            "{name} lacks DB admission"
        );
        for direct in ["block_in_place(", "spawn_blocking("] {
            assert!(
                !source.contains(direct),
                "{name} bypasses DB admission with {direct}"
            );
        }
    }
}

/// Mint a port-forward data-plane ticket (#1506). Re-exported so the proxy
/// socket's `Register` handler can hand one to a capable proxy without
/// depending on the ticket module's internals.
pub(crate) fn mint_tunnel_ticket(
    jwt_secret: &str,
    session_id: uuid::Uuid,
    session_key: &uuid::Uuid,
    gen: u64,
    sizing: shared::TunnelSizing,
) -> Option<String> {
    tunnel_ticket::mint(
        jwt_secret,
        session_id,
        session_key,
        gen,
        sizing,
        chrono::Utc::now().timestamp(),
    )
}

use axum::{
    extract::{ws::WebSocketUpgrade, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use tower_cookies::Cookies;
use tracing::{info, warn};

use crate::AppState;

/// Message/frame size ceiling for the proxy session socket.
///
/// `FileDownloadResponse` carries a whole file as ONE base64 text message
/// (`claude-session-lib read_download_file`), and tokio-tungstenite does not
/// fragment on send — so the receiver's frame limit is the effective file-size
/// ceiling. The defaults (16 MiB frame / 64 MiB message) silently closed the
/// socket for downloads over ~12 MiB on disk while `files::MAX_PULL_BYTES`
/// advertised 25 MiB; from the user's side the session appeared to crash.
/// 48 MiB covers the 25 MiB cap after base64 (~33.4 MiB) plus JSON envelope
/// with room to spare. A unit test in `handlers::files` pins the invariant so
/// the two constants cannot drift apart again.
pub const SESSION_WS_MAX_MESSAGE_BYTES: usize = 48 * 1024 * 1024;

pub async fn handle_session_websocket(
    ws: WebSocketUpgrade,
    State(app_state): State<Arc<AppState>>,
) -> Response {
    let request_span = tracing::Span::current();
    ws.max_frame_size(SESSION_WS_MAX_MESSAGE_BYTES)
        .max_message_size(SESSION_WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            proxy_socket::handle_session_socket(socket, app_state).instrument(request_span)
        })
}

/// Upgrade for the dedicated binary port-forward data plane (#1506).
///
/// Deliberately unauthenticated at the HTTP layer, exactly like `/ws/session`:
/// the credential is the `Hello` ticket carried in the first frame, which also
/// binds the socket to one control-connection generation. Nothing is registered
/// and no frames are routed until that ticket verifies.
pub async fn handle_tunnel_data_websocket(
    ws: WebSocketUpgrade,
    State(app_state): State<Arc<AppState>>,
) -> Response {
    let request_span = tracing::Span::current();
    ws.on_upgrade(move |socket| {
        tunnel_socket::handle_tunnel_data_socket(socket, app_state).instrument(request_span)
    })
}

pub async fn handle_launcher_websocket(
    ws: WebSocketUpgrade,
    State(app_state): State<Arc<AppState>>,
) -> Response {
    let request_span = tracing::Span::current();
    let peer_ip = crate::log_context::peer_ip();
    ws.on_upgrade(move |socket| {
        crate::log_context::with_request_peer(
            peer_ip,
            launcher_socket::handle_launcher_socket(socket, app_state).instrument(request_span),
        )
    })
}

// Deliberately no Debug: a query ticket is a credential.
#[derive(serde::Deserialize)]
pub struct ClientSocketQuery {
    ticket: Option<String>,
    /// Narrows cookie authority for a browser view; never authenticates it.
    account: Option<String>,
}

pub async fn handle_web_client_websocket(
    ws: WebSocketUpgrade,
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
    Query(query): Query<ClientSocketQuery>,
) -> Response {
    if let Some(ticket) = query.ticket {
        if query.account.is_some() || headers.contains_key(axum::http::header::AUTHORIZATION) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let state = app_state.clone();
        let auth = app_state
            .db_pool
            .run_db_work(move || {
                crate::handlers::federation::tickets::consume(&state, &ticket, &headers)
            })
            .await
            .and_then(std::convert::identity);
        return match auth {
            Ok(auth) => {
                let user_id = auth.user_id;
                let request_span = tracing::Span::current();
                ws.on_upgrade(move |socket| {
                    web_client_socket::handle_web_client_socket(
                        socket,
                        app_state,
                        user_id,
                        Some(auth),
                        None,
                    )
                    .instrument(request_span)
                })
            }
            Err(error) => error.into_response(),
        };
    }
    let state = app_state.clone();
    let identity = app_state
        .db_pool
        .run_db_work(move || {
            browser_socket_identity(&state, &headers, &cookies, query.account.as_deref())
        })
        .await;
    let (user_id, browser_consent_until) = match identity {
        Ok(Ok(identity)) => identity,
        Ok(Err(response)) => return *response,
        Err(error) => return error.into_response(),
    };
    info!("Authenticated WebSocket upgrade for user: {}", user_id);
    let request_span = tracing::Span::current();
    ws.on_upgrade(move |socket| {
        web_client_socket::handle_web_client_socket(
            socket,
            app_state,
            user_id,
            None,
            browser_consent_until,
        )
        .instrument(request_span)
    })
}

/// A stalled transport must release its queued and in-flight payloads. A send
/// timeout ends the connection: cancellation makes delivery uncertain, so the
/// same socket must never be reused after an error.
struct DeadlineSender<T: ws_bridge::WsCodec>(ws_bridge::WsSender<T>);
impl<T: ws_bridge::WsCodec> DeadlineSender<T> {
    async fn send(&mut self, message: T) -> Result<(), ws_bridge::SendError> {
        tokio::time::timeout(std::time::Duration::from_secs(15), self.0.send(message))
            .await
            .unwrap_or(Err(ws_bridge::SendError::Closed))
    }
    async fn close(&mut self) -> Result<(), ws_bridge::SendError> {
        tokio::time::timeout(std::time::Duration::from_secs(15), self.0.close())
            .await
            .unwrap_or(Err(ws_bridge::SendError::Closed))
    }
}

fn browser_socket_identity(
    app_state: &AppState,
    headers: &HeaderMap,
    cookies: &Cookies,
    account: Option<&str>,
) -> Result<(uuid::Uuid, Option<i64>), Box<Response>> {
    // Session tokens cannot act with dashboard authority.
    crate::auth::require_manual_launch_credential(app_state, headers)
        .map_err(|error| Box::new(error.into_response()))?;
    let user_id =
        crate::auth::extract_user_id(app_state, Some(headers), cookies).map_err(|_| {
            warn!("Unauthenticated WebSocket connection attempt to /ws/client");
            Box::new(StatusCode::UNAUTHORIZED.into_response())
        })?;

    // A cookie changed in another tab must never authorize queued input as
    // a different user, even when both users can edit the same session.
    if account.is_some_and(|expected| expected.parse::<uuid::Uuid>().ok() != Some(user_id)) {
        return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
    }

    // Only a signed home-browser cookie can attest to a managed decision.
    let browser_consent_until = if headers.contains_key(axum::http::header::AUTHORIZATION) {
        None
    } else {
        crate::auth::web_session::verified_at(
            cookies,
            &app_state.cookie_key,
            chrono::Utc::now().timestamp(),
        )
        .filter(|(id, _)| *id == user_id)
        .map(|(_, expires)| expires)
    };
    Ok((user_id, browser_consent_until))
}
