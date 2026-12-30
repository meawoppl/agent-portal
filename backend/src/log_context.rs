//! Operational context using stable account IDs. Never record credentials,
//! cookies, query strings or bodies.
use axum::{
    extract::{ConnectInfo, MatchedPath, Request, State},
    middleware::Next,
    response::Response,
};
use diesel::prelude::*;
use std::net::SocketAddr;
use tracing::Instrument;
use uuid::Uuid;

tokio::task_local! {
    static REQUEST_PEER_IP: Option<std::net::IpAddr>;
}

pub(crate) fn request_peer(request: &Request) -> Option<std::net::IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip())
}

pub(crate) fn peer_ip() -> Option<std::net::IpAddr> {
    REQUEST_PEER_IP.try_with(|peer| *peer).ok().flatten()
}

pub(crate) async fn with_request_peer<T>(
    request_peer: Option<std::net::IpAddr>,
    run: impl std::future::Future<Output = T>,
) -> T {
    REQUEST_PEER_IP.scope(request_peer, run).await
}

pub(crate) fn with_request_peer_sync<T>(
    request_peer: Option<std::net::IpAddr>,
    run: impl FnOnce() -> T,
) -> T {
    REQUEST_PEER_IP.sync_scope(request_peer, run)
}

/// Bound user-controlled labels and prevent multiline log injection.
pub fn label(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect()
}

pub fn record_user(user: &crate::models::User) {
    tracing::Span::current().record("user_id", tracing::field::display(user.id));
}

/// Called once at socket registration, not on streamed output or heartbeats.
pub fn record_session(conn: &mut PgConnection, id: Uuid) {
    use crate::schema::sessions;
    let span = tracing::Span::current();
    span.record("session_id", tracing::field::display(id));
    let row = sessions::table
        .filter(sessions::id.eq(id))
        .select((
            sessions::session_name,
            sessions::hostname,
            sessions::user_id,
        ))
        .first::<(String, String, Uuid)>(conn);
    if let Ok((name, host, user_id)) = row {
        span.record("session_name", label(&name));
        span.record("computer", label(&host));
        span.record("owner_id", tracing::field::display(user_id));
    } else {
        for field in ["session_name", "computer", "owner_id"] {
            span.record(field, "unknown");
        }
    }
}

/// Header that correlates one request across Traefik's access log, this
/// process's log lines and the client.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Use the caller's `X-Request-Id` when it is a plausible token (so a proxy's
/// id carries through), and mint one otherwise. Anything long or containing
/// characters outside a conservative set is replaced, never echoed.
fn request_id(request: &Request) -> String {
    request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|id| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        })
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string())
}

/// The session a portal route acts on, read from the URL segment the matched
/// template names `{id}` or `{session_id}` right after `sessions`.
fn path_session_id(template: &str, path: &str) -> Option<Uuid> {
    let template: Vec<&str> = template.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    (1..template.len().min(path.len()))
        .find(|&i| template[i - 1] == "sessions" && matches!(template[i], "{id}" | "{session_id}"))
        .and_then(|i| path[i].parse().ok())
}

/// The peer is the TCP peer, possibly a reverse proxy. Forwarded addresses are
/// explicitly labelled as reported/untrusted; neither is used for authorization.
///
/// `kind` is `portal` for the portal's own routes and `forward` for a
/// `{label}.{forward domain}` host, whose `forward` label names the forward.
/// `session_id` is filled from the URL here, by the forward gate, or at socket
/// registration; `user_id` by authentication; `status` and `latency_ms` when
/// the response is ready.
fn request_span(
    request: &Request,
    forward_domain: Option<&str>,
    request_id: &str,
) -> tracing::Span {
    let peer = request_peer(request)
        .map(|peer| peer.to_string())
        .unwrap_or_else(|| "unknown".into());
    let header = |name| {
        request
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(label)
            .unwrap_or_default()
    };
    let forward_label = forward_domain.and_then(|domain| {
        request
            .headers()
            .get("host")
            .and_then(|h| h.to_str().ok())
            .and_then(|host| crate::handlers::forward_proxy::parse_forward_host(host, domain))
    });
    let template = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str());
    let (kind, route) = match (&forward_label, template) {
        (Some(_), _) => ("forward", "<forwarded app>"),
        (None, Some(template)) => ("portal", template),
        (None, None) => ("portal", "<unmatched>"),
    };
    let span = tracing::info_span!("request", request_id = %request_id, kind, method = %request.method(), route = %route,
        forward = tracing::field::Empty,
        peer_ip = %peer, reported_forwarded_for = %header("x-forwarded-for"), user_agent = %header("user-agent"),
        user_id = tracing::field::Empty,
        session_id = tracing::field::Empty, session_name = tracing::field::Empty,
        computer = tracing::field::Empty, owner_id = tracing::field::Empty,
        status = tracing::field::Empty, latency_ms = tracing::field::Empty);
    if let Some(label) = &forward_label {
        span.record("forward", label.as_str());
    }
    if let Some(id) = template
        .filter(|_| forward_label.is_none())
        .and_then(|template| path_session_id(template, request.uri().path()))
    {
        span.record("session_id", tracing::field::display(id));
    }
    span
}

/// Routine probes that would otherwise dominate the completion log.
fn is_health_probe(route: &str) -> bool {
    matches!(route, "/api/health" | "/health")
}

/// Why a request failed, attached as a response extension by the code that
/// chose the status ([`AppError`] and the forward proxy). Both fields are
/// static, so neither a client, an upstream app, nor an agent's own output
/// can put text into the log through them.
///
/// [`AppError`]: crate::errors::AppError
#[derive(Debug, Clone, Copy)]
pub struct FailureReason {
    pub code: &'static str,
    pub message: &'static str,
}

/// One completion line per request (#2581): status and latency on the request
/// span, so it carries the route, kind, request id and whichever user and
/// session were resolved. A 5xx is a WARN naming its reason (#2582); health
/// probes that succeed are not logged.
fn log_completion(
    span: &tracing::Span,
    route: &str,
    response: &Response,
    elapsed: std::time::Duration,
) {
    let status = response.status();
    crate::operational_metrics::record_request(status.as_u16(), elapsed);
    let latency_ms = (elapsed.as_secs_f64() * 10_000.0).round() / 10.0;
    span.record("status", status.as_u16());
    span.record("latency_ms", latency_ms);
    let _entered = span.enter();
    if status.is_server_error() {
        match response.extensions().get::<FailureReason>() {
            Some(reason) => tracing::warn!(
                error_code = reason.code,
                error = reason.message,
                "request failed"
            ),
            None => tracing::warn!("request failed"),
        }
    } else if !(is_health_probe(route) && status.is_success()) {
        tracing::info!("request completed");
    }
}

pub async fn request_context(
    State(state): State<std::sync::Arc<crate::AppState>>,
    request: Request,
    next: Next,
) -> Response {
    trace_request(state.forward_domain.as_deref(), request, next).await
}

async fn trace_request(forward_domain: Option<&str>, request: Request, next: Next) -> Response {
    let started = std::time::Instant::now();
    let request_id = request_id(&request);
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let span = request_span(&request, forward_domain, &request_id);
    let in_flight = crate::lifecycle::InFlight::start(if route.is_empty() {
        "<forwarded or unmatched>"
    } else {
        &route
    });
    let mut response = with_request_peer(
        request_peer(&request),
        next.run(request).instrument(span.clone()),
    )
    .await;
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    log_completion(&span, &route, &response, started.elapsed());
    // Streams outlive this function; the shutdown drain names them by route.
    crate::lifecycle::TrackedBody::wrap(response, in_flight)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[derive(Clone, Default)]
    struct Buffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    std::thread_local! {
        static CAPTURE: std::cell::RefCell<Option<(Buffer, bool)>> = const { std::cell::RefCell::new(None) };
    }

    /// Writes each formatted event into the calling thread's capture buffer,
    /// if one is active, and discards it otherwise.
    struct ThreadCapture {
        json: bool,
    }
    impl std::io::Write for ThreadCapture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            CAPTURE.with(|slot| {
                if let Some((buffer, json)) = slot.borrow().as_ref() {
                    if *json == self.json {
                        buffer.0.lock().unwrap().extend_from_slice(bytes);
                    }
                }
            });
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Start capturing this thread's log output.
    ///
    /// One global subscriber routes into per-thread buffers, rather than a
    /// scoped subscriber per test. tracing caches each callsite's interest
    /// process-wide, and scoped dispatchers coming and going on parallel test
    /// threads could leave a callsite cached as uninterested, so a test's own
    /// log line silently went missing. Tests must not install scoped
    /// subscribers (`with_default`, `with_subscriber`) for the same reason.
    fn begin_capture(json: bool) -> Buffer {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            use tracing_subscriber::prelude::*;
            let text = tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(|| ThreadCapture { json: false });
            let json = tracing_subscriber::fmt::layer()
                .fmt_fields(tracing_subscriber::fmt::format::JsonFields::new())
                .event_format(crate::log_format::FlatJson)
                .with_writer(|| ThreadCapture { json: true });
            let subscriber = tracing_subscriber::registry().with(text).with(json);
            tracing::subscriber::set_global_default(subscriber)
                .expect("backend unit tests install no other global subscriber");
        });
        let output = Buffer::default();
        CAPTURE.with(|slot| *slot.borrow_mut() = Some((output.clone(), json)));
        output
    }

    fn end_capture(output: Buffer) -> String {
        CAPTURE.with(|slot| *slot.borrow_mut() = None);
        let bytes = output.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// Run `f` and return what it logged on this thread.
    pub(crate) fn capture(f: impl FnOnce()) -> String {
        let output = begin_capture(false);
        f();
        end_capture(output)
    }

    /// Await `f` and return what it logged on this thread. Only meaningful on
    /// a current-thread runtime (`#[tokio::test]`'s default), where every poll
    /// of `f` happens on the capturing thread.
    pub(crate) async fn capture_async(f: impl std::future::Future<Output = ()>) -> String {
        let output = begin_capture(false);
        f.await;
        end_capture(output)
    }

    #[test]
    fn json_flattens_nested_and_late_recorded_span_fields() {
        let output = begin_capture(true);
        let request = tracing::info_span!(
            "request_example",
            request_id = "rid-1",
            status = tracing::field::Empty
        );
        request.record("status", 503_u16);
        request.in_scope(|| {
            tracing::info_span!("socket_example", session_id = "session-1").in_scope(|| {
                tracing::warn!(retryable = false, "example failure");
            });
        });
        let line = end_capture(output);
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["request_id"], "rid-1");
        assert_eq!(event["session_id"], "session-1");
        assert_eq!(event["status"], 503);
        assert_eq!(event["retryable"], false);
        assert_eq!(event["message"], "example failure");
    }

    #[test]
    fn request_context_logs_plain_addresses_but_no_query_or_credentials() {
        let mut request = Request::builder()
            .uri("/api/sessions?ticket=secret-query")
            .header("authorization", "Bearer secret-bearer")
            .header("cookie", "secret-cookie")
            .header("x-forwarded-for", "203.0.113.9")
            .header("user-agent", "test-agent")
            .body(axum::body::Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let logs = capture(|| {
            request_span(&request, None, "rid-1").in_scope(|| tracing::warn!("example rejection"))
        });
        for expected in ["<unmatched>", "127.0.0.1", "203.0.113.9", "test-agent"] {
            assert!(logs.contains(expected), "{logs}");
        }
        request
            .headers_mut()
            .insert("host", "demo.portal.example.test".parse().unwrap());
        *request.uri_mut() = "/secret-app-path/credential".parse().unwrap();
        let forwarded_logs = capture(|| {
            request_span(&request, Some("portal.example.test"), "rid-2")
                .in_scope(|| tracing::warn!("forward failed"))
        });
        assert!(forwarded_logs.contains("forwarded app"));
        assert!(
            forwarded_logs.contains("kind=\"forward\""),
            "{forwarded_logs}"
        );
        assert!(
            forwarded_logs.contains("forward=\"demo\""),
            "{forwarded_logs}"
        );
        assert!(!forwarded_logs.contains("secret-app-path"));
        for secret in ["secret-query", "secret-bearer", "secret-cookie", "Some("] {
            assert!(!logs.contains(secret), "{logs}");
        }
    }

    #[tokio::test]
    async fn routed_request_uses_template_instead_of_sensitive_path_segments() {
        use tower::ServiceExt;
        let router = axum::Router::new().route(
            "/api/example/{id}",
            axum::routing::get(|request: Request| async move {
                request_span(&request, None, "rid-3").in_scope(|| tracing::warn!("example"));
                axum::http::StatusCode::OK
            }),
        );
        let logs = capture_async(async {
            router
                .oneshot(
                    Request::builder()
                        .uri("/api/example/private-value?token=secret")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
        })
        .await;
        assert!(logs.contains("/api/example/{id}"), "{logs}");
        assert!(!logs.contains("private-value"));
        assert!(!logs.contains("secret"));
    }

    /// Run `request` through `request_context` over a router with one route,
    /// returning the response and what was logged.
    async fn through_middleware(
        route: &str,
        handler: axum::routing::MethodRouter,
        request: Request,
    ) -> (Response, String) {
        use tower::ServiceExt;
        let router = axum::Router::new()
            .route(route, handler)
            .layer(axum::middleware::from_fn(
                crate::errors::negotiate_error_body,
            ))
            .layer(axum::middleware::from_fn(|request: Request, next: Next| {
                trace_request(None, request, next)
            }));
        let mut response = None;
        let logs = capture_async(async {
            response = Some(router.oneshot(request).await.unwrap());
        })
        .await;
        (response.unwrap(), logs)
    }

    fn get(uri: &str) -> Request {
        Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn completion_line_carries_status_latency_route_and_session() {
        let id = Uuid::new_v4();
        let (response, logs) = through_middleware(
            "/api/sessions/{id}/messages",
            axum::routing::get(|| async { axum::http::StatusCode::OK }),
            get(&format!("/api/sessions/{id}/messages")),
        )
        .await;
        let line = logs
            .lines()
            .find(|l| l.contains("request completed"))
            .expect(&logs);
        for expected in [
            "status=200",
            "latency_ms=",
            "kind=\"portal\"",
            "route=/api/sessions/{id}/messages",
            &format!("session_id={id}"),
        ] {
            assert!(line.contains(expected), "missing {expected}: {line}");
        }
        let request_id = response.headers()[REQUEST_ID_HEADER].to_str().unwrap();
        assert!(line.contains(&format!("request_id={request_id}")), "{line}");
    }

    #[tokio::test]
    async fn a_valid_incoming_request_id_is_kept_and_a_hostile_one_replaced() {
        let handler = || axum::routing::get(|| async { axum::http::StatusCode::OK });
        let mut request = get("/api/ping");
        request
            .headers_mut()
            .insert(REQUEST_ID_HEADER, "traefik-abc.123".parse().unwrap());
        let (response, logs) = through_middleware("/api/ping", handler(), request).await;
        assert_eq!(response.headers()[REQUEST_ID_HEADER], "traefik-abc.123");
        assert!(logs.contains("request_id=traefik-abc.123"), "{logs}");

        let mut request = get("/api/ping");
        request
            .headers_mut()
            .insert(REQUEST_ID_HEADER, "evil id\twith spaces".parse().unwrap());
        let (response, logs) = through_middleware("/api/ping", handler(), request).await;
        let minted = response.headers()[REQUEST_ID_HEADER].to_str().unwrap();
        assert_eq!(minted.len(), 32, "{minted}");
        assert!(!logs.contains("evil"), "{logs}");
    }

    #[tokio::test]
    async fn a_5xx_is_a_warning_that_names_its_reason() {
        let (response, logs) = through_middleware(
            "/api/flaky",
            axum::routing::get(|| async {
                crate::errors::AppError::ServiceUnavailable("Archive store is not configured")
            }),
            get("/api/flaky"),
        )
        .await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let line = logs
            .lines()
            .find(|l| l.contains("request failed"))
            .expect(&logs);
        for expected in [
            "WARN",
            "status=503",
            "error_code=\"service_unavailable\"",
            "Archive store is not configured",
            "route=/api/flaky",
        ] {
            assert!(line.contains(expected), "missing {expected}: {line}");
        }
    }

    /// Dynamic error text (an agent CLI's own output) reaches the client but
    /// not the log, and a forward error header an upstream app sets on its own
    /// response is not mistaken for the portal's reason.
    #[tokio::test]
    async fn only_static_reasons_reach_the_log() {
        let (response, logs) = through_middleware(
            "/api/login",
            axum::routing::get(|| async {
                crate::errors::AppError::BadGatewayMessage("token=leaked\nfake line".into())
            }),
            get("/api/login"),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::BAD_GATEWAY);
        assert!(logs.contains("error_code=\"bad_gateway\""), "{logs}");
        assert!(!logs.contains("leaked"), "{logs}");

        let (_, logs) = through_middleware(
            "/api/upstream",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::BAD_GATEWAY,
                    [("x-portal-forward-error", "spoofed_code")],
                )
            }),
            get("/api/upstream"),
        )
        .await;
        assert!(logs.contains("request failed"), "{logs}");
        assert!(!logs.contains("spoofed_code"), "{logs}");
    }

    #[tokio::test]
    async fn successful_health_probes_are_not_logged() {
        let (_, logs) = through_middleware(
            "/api/health",
            axum::routing::get(|| async { axum::http::StatusCode::OK }),
            get("/api/health"),
        )
        .await;
        assert!(!logs.contains("request completed"), "{logs}");
    }

    #[test]
    fn session_id_comes_only_from_a_sessions_id_segment() {
        let id = Uuid::new_v4();
        assert_eq!(
            path_session_id(
                "/api/sessions/{id}/messages",
                &format!("/api/sessions/{id}/messages")
            ),
            Some(id)
        );
        assert_eq!(
            path_session_id(
                "/api/agent/sessions/{session_id}/progress",
                &format!("/api/agent/sessions/{id}/progress")
            ),
            Some(id)
        );
        assert_eq!(
            path_session_id("/api/users/{id}", &format!("/api/users/{id}")),
            None
        );
        assert_eq!(
            path_session_id("/api/sessions/{id}", "/api/sessions/not-a-uuid"),
            None
        );
    }

    #[test]
    fn labels_are_readable_bounded_and_single_line() {
        assert_eq!(label("line\n\r\tbreak"), "linebreak");
        assert_eq!(label(&"é".repeat(300)).chars().count(), 256);
    }
}
