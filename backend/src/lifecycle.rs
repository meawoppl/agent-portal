//! Startup and shutdown as the journal sees them (#2584): which build ran with
//! which effective configuration, and on shutdown, how long each stage took
//! and what, if anything, held the process up.
//!
//! Shutdown runs in three bounded stages, so a container stop never waits out
//! Docker's kill timeout: notify clients ([`CLIENT_NOTICE_GRACE`]), drain
//! in-flight HTTP responses ([`DRAIN_TIMEOUT`]), then stop the runtime, whose
//! blocking pool gets [`RUNTIME_SHUTDOWN_TIMEOUT`] to finish before it is
//! abandoned.
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// How long clients get to read the shutdown notice before the drain starts.
pub const CLIENT_NOTICE_GRACE: Duration = Duration::from_millis(500);
/// How long in-flight HTTP responses get to finish after the notice.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the blocking pool gets once the server has stopped.
pub const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

static SIGNAL_AT: OnceLock<Instant> = OnceLock::new();

/// Log the build and the effective, non-secret configuration at startup.
pub fn log_startup(state: &crate::AppState, listen: std::net::SocketAddr) {
    let build = crate::BUILD_INFO;
    let pool = state.db_pool.state();
    tracing::info!(
        version = build.version,
        git_sha = build.git_hash,
        build_time = build.build_time,
        image = std::env::var("PORTAL_IMAGE").ok().as_deref().unwrap_or("unset"),
        listen = %listen,
        public_url = %state.public_url,
        dev_mode = state.dev_mode,
        db_pool_max = state.db_pool.max_size(),
        db_pool_idle = pool.idle_connections,
        message_retention_count = state.message_retention_count,
        message_retention_days = state.message_retention_days,
        session_max_age_days = state.session_max_age_days,
        forward_domain = state.forward_domain.as_deref().unwrap_or("disabled"),
        archive = if state.archive.is_some() { "enabled" } else { "disabled" },
        "startup: serving"
    );
}

/// Mark the start of shutdown. Returns false if it had already started.
pub fn signal_received(signal: &'static str) -> bool {
    if SIGNAL_AT.set(Instant::now()).is_err() {
        return false;
    }
    tracing::info!(
        signal,
        in_flight_requests = in_flight_count(),
        open_sockets = %open_sockets(),
        "shutdown: {signal} received"
    );
    true
}

/// Open WebSockets by type, e.g. `client=12 session=3 launcher=2 proxy=0`.
fn open_sockets() -> String {
    crate::operational_metrics::open_sockets()
        .iter()
        .map(|(kind, open)| format!("{kind}={open}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The last shutdown lines, logged by `main` once the runtime has stopped.
/// Upgraded WebSocket tasks are detached from the HTTP server, so they close
/// during the runtime stop; the final disconnect roll-up is flushed after it.
pub fn finished(runtime_elapsed: Duration) {
    crate::operational_metrics::flush_disconnects();
    let runtime_s = runtime_elapsed.as_secs_f64();
    if runtime_elapsed >= RUNTIME_SHUTDOWN_TIMEOUT {
        tracing::warn!(
            runtime_s,
            "shutdown: blocking tasks still running at the runtime deadline were abandoned"
        );
    }
    tracing::info!(
        total_s = since_signal(),
        runtime_s,
        open_sockets = %open_sockets(),
        "shutdown: complete"
    );
}

/// Seconds since the shutdown signal, or 0 before one arrived.
pub fn since_signal() -> f64 {
    SIGNAL_AT.get().map_or(0.0, |at| at.elapsed().as_secs_f64())
}

/// Wait out the drain after the signal, then name what is still running.
/// Never resolves before a signal.
pub async fn drain_deadline() {
    loop {
        if let Some(at) = SIGNAL_AT.get() {
            let deadline = *at + CLIENT_NOTICE_GRACE + DRAIN_TIMEOUT;
            tokio::time::sleep_until(deadline.into()).await;
            // Response bodies still streaming are named by route; sockets are
            // counted separately, since an upgraded WebSocket no longer holds
            // an HTTP response.
            let stuck = in_flight_routes();
            tracing::warn!(
                after_s = since_signal(),
                in_flight_requests = stuck.iter().map(|(_, n)| n).sum::<usize>(),
                routes = ?stuck,
                open_sockets = %open_sockets(),
                "shutdown: HTTP drain timed out; abandoning in-flight responses"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Every request still holding its response body, by route. A request leaves
/// this set when its body finishes or is dropped, so a long stream shows here
/// even after its headers went out.
static IN_FLIGHT: OnceLock<Mutex<HashMap<u64, &'static str>>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn in_flight() -> std::sync::MutexGuard<'static, HashMap<u64, &'static str>> {
    IN_FLIGHT
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn in_flight_count() -> usize {
    in_flight().len()
}

fn in_flight_routes() -> Vec<(&'static str, usize)> {
    let mut by_route: HashMap<&'static str, usize> = HashMap::new();
    for route in in_flight().values() {
        *by_route.entry(route).or_default() += 1;
    }
    let mut routes: Vec<_> = by_route.into_iter().collect();
    routes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    routes
}

/// Route templates are few and fixed, so each is interned once and the
/// registry stores a `&'static str`.
fn intern(route: &str) -> &'static str {
    static ROUTES: OnceLock<Mutex<std::collections::HashSet<&'static str>>> = OnceLock::new();
    let mut routes = ROUTES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match routes.get(route) {
        Some(interned) => interned,
        None => {
            let interned: &'static str = Box::leak(route.to_owned().into_boxed_str());
            routes.insert(interned);
            interned
        }
    }
}

/// Holds a request's place in the in-flight set until dropped.
pub struct InFlight(u64);

impl InFlight {
    pub fn start(route: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Relaxed);
        in_flight().insert(id, intern(route));
        Self(id)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        in_flight().remove(&self.0);
    }
}

/// A response body that keeps its request in the in-flight set until the
/// body is finished or dropped.
pub struct TrackedBody {
    inner: axum::body::Body,
    _in_flight: InFlight,
}

impl TrackedBody {
    pub fn wrap(
        response: axum::response::Response,
        in_flight: InFlight,
    ) -> axum::response::Response {
        response.map(|inner| {
            axum::body::Body::new(TrackedBody {
                inner,
                _in_flight: in_flight,
            })
        })
    }
}

impl http_body::Body for TrackedBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn a_request_stays_in_flight_until_its_body_is_done() {
        let route = "/api/test/in-flight-tracking";
        let count = || {
            in_flight_routes()
                .into_iter()
                .find(|(r, _)| *r == route)
                .map_or(0, |(_, n)| n)
        };
        let response = axum::response::Response::new(axum::body::Body::from("body"));
        let tracked = TrackedBody::wrap(response, InFlight::start(route));
        assert_eq!(count(), 1, "headers sent, body pending");
        let bytes = tracked.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"body");
        assert_eq!(count(), 0, "body finished and dropped");
    }

    #[test]
    fn routes_are_interned_once() {
        assert!(std::ptr::eq(
            intern("/api/x"),
            intern(&String::from("/api/x"))
        ));
    }
}
