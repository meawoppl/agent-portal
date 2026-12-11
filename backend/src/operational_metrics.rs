//! Bounded in-process counters for minute-by-minute operational diagnosis.
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

const LATENCY_MS: [u64; 12] = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1000, 3000, 10000];

#[derive(Default)]
struct Window {
    requests: u64,
    errors: u64,
    latency: [u64; LATENCY_MS.len() + 1],
    disconnects: BTreeMap<(&'static str, &'static str), u64>,
}

static WINDOW: Mutex<Window> = Mutex::new(Window {
    requests: 0,
    errors: 0,
    latency: [0; LATENCY_MS.len() + 1],
    disconnects: BTreeMap::new(),
});
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

pub(crate) fn begin_shutdown() {
    SHUTTING_DOWN.store(true, Relaxed);
}

static POOL_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static ARCHIVE_LAST_RUN: AtomicU64 = AtomicU64::new(0);
static RETENTION_LAST_RUN: AtomicU64 = AtomicU64::new(0);
static OPEN_SOCKETS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cumulative process counters. Reading the admin endpoint must never drain
/// the minute windows consumed by the existing health logger.
#[derive(Default)]
struct Counters {
    proxy_resumes: AtomicU64,
    proxy_register_failures: AtomicU64,
    archive_completed: AtomicU64,
    archive_session_failures: AtomicU64,
    archive_pass_failures: AtomicU64,
    retention_deleted: AtomicU64,
    retention_requeued: AtomicU64,
    retention_pass_failures: AtomicU64,
}
static TOTALS: std::sync::LazyLock<Counters> = std::sync::LazyLock::new(Counters::default);

pub(crate) fn proxy_registration(success: bool, resuming: bool) {
    if !success {
        TOTALS.proxy_register_failures.fetch_add(1, Relaxed);
    } else if resuming {
        TOTALS.proxy_resumes.fetch_add(1, Relaxed);
    }
}

pub(crate) fn archive_result(result: Option<(usize, usize)>) {
    match result {
        Some((archived, failed)) => {
            TOTALS.archive_completed.fetch_add(archived as u64, Relaxed);
            TOTALS
                .archive_session_failures
                .fetch_add(failed as u64, Relaxed);
        }
        None => {
            TOTALS.archive_pass_failures.fetch_add(1, Relaxed);
        }
    }
}

pub(crate) fn retention_result(result: Option<(usize, usize)>) {
    match result {
        Some((deleted, requeued)) => {
            TOTALS.retention_deleted.fetch_add(deleted as u64, Relaxed);
            TOTALS
                .retention_requeued
                .fetch_add(requeued as u64, Relaxed);
        }
        None => {
            TOTALS.retention_pass_failures.fetch_add(1, Relaxed);
        }
    }
}

#[derive(serde::Serialize)]
pub(crate) struct OperationalStats {
    db_pool_pending_checkouts: usize,
    pending_input_rows: i64,
    pending_input_rows_truncated: bool,
    proxy_resumes_total: u64,
    proxy_registration_failures_total: u64,
    archived_sessions_total: u64,
    archive_session_failures_total: u64,
    archive_pass_failures_total: u64,
    retention_deleted_messages_total: u64,
    retention_requeued_sessions_total: u64,
    retention_pass_failures_total: u64,
    archive_last_started_unix_s: u64,
    retention_last_started_unix_s: u64,
}

/// Cap the scan during an outage, when the backlog is largest and the
/// database has the least spare capacity for monitoring queries.
pub(crate) fn operational_stats(
    state: &crate::AppState,
) -> Result<OperationalStats, crate::errors::AppError> {
    use diesel::prelude::*;
    #[derive(QueryableByName)]
    struct Backlog {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        count: i64,
    }
    const LIMIT: i64 = 10_000;
    let count = diesel::sql_query(
        "SELECT count(*) AS count FROM (SELECT 1 FROM pending_inputs LIMIT $1) AS backlog",
    )
    .bind::<diesel::sql_types::BigInt, _>(LIMIT + 1)
    .get_result::<Backlog>(&mut state.conn()?)?
    .count;
    Ok(OperationalStats {
        db_pool_pending_checkouts: state.db_pool.pending_checkouts(),
        pending_input_rows: count.min(LIMIT),
        pending_input_rows_truncated: count > LIMIT,
        proxy_resumes_total: TOTALS.proxy_resumes.load(Relaxed),
        proxy_registration_failures_total: TOTALS.proxy_register_failures.load(Relaxed),
        archived_sessions_total: TOTALS.archive_completed.load(Relaxed),
        archive_session_failures_total: TOTALS.archive_session_failures.load(Relaxed),
        archive_pass_failures_total: TOTALS.archive_pass_failures.load(Relaxed),
        retention_deleted_messages_total: TOTALS.retention_deleted.load(Relaxed),
        retention_requeued_sessions_total: TOTALS.retention_requeued.load(Relaxed),
        retention_pass_failures_total: TOTALS.retention_pass_failures.load(Relaxed),
        archive_last_started_unix_s: ARCHIVE_LAST_RUN.load(Relaxed),
        retention_last_started_unix_s: RETENTION_LAST_RUN.load(Relaxed),
    })
}

pub(crate) fn record_request(status: u16, elapsed: Duration) {
    let mut window = WINDOW
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    window.requests += 1;
    window.errors += u64::from((500..600).contains(&status));
    let index = LATENCY_MS.partition_point(|ms| elapsed > Duration::from_millis(*ms));
    window.latency[index] += 1;
}

#[derive(Debug)]
pub(crate) struct PoolEvents;
impl diesel::r2d2::HandleEvent for PoolEvents {
    fn handle_timeout(&self, _: diesel::r2d2::event::TimeoutEvent) {
        POOL_TIMEOUTS.fetch_add(1, Relaxed);
    }
}

pub(crate) fn retention_ran() {
    RETENTION_LAST_RUN.store(chrono::Utc::now().timestamp().unsigned_abs(), Relaxed);
}

pub(crate) fn archive_ran() {
    ARCHIVE_LAST_RUN.store(chrono::Utc::now().timestamp().unsigned_abs(), Relaxed);
}

pub(crate) fn transport_reason(error: &(dyn std::error::Error + 'static)) -> &'static str {
    let mut source = Some(error);
    while let Some(error) = source {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ) {
                return "client_reset";
            }
        }
        // Tungstenite reports an EOF without the RFC 6455 close handshake
        // as a protocol error, including when there's no underlying I/O error.
        if error.to_string()
            == "WebSocket protocol error: Connection reset without closing handshake"
        {
            return "client_reset";
        }
        source = error.source();
    }
    "transport_error"
}

#[derive(Clone, Copy)]
pub(crate) enum SocketKind {
    Client,
    Session,
    Launcher,
    Proxy,
}

impl SocketKind {
    fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Session => "session",
            Self::Launcher => "launcher",
            Self::Proxy => "proxy",
        }
    }
}

pub(crate) struct SocketLifetime {
    kind: SocketKind,
    started: Instant,
    pub session_id: Option<Uuid>,
    pub cancellation_reason: Option<Arc<OnceLock<&'static str>>>,
    pub reason: &'static str,
}

impl SocketLifetime {
    pub(crate) fn receive_error(&mut self, error: &ws_bridge::RecvError) {
        match error {
            ws_bridge::RecvError::Transport(error) => self.reason = transport_reason(error),
            ws_bridge::RecvError::Closed => self.reason = "peer_closed",
            _ => {}
        }
    }

    pub(crate) fn new(kind: SocketKind) -> Self {
        OPEN_SOCKETS[kind as usize].fetch_add(1, Relaxed);
        Self {
            kind,
            started: Instant::now(),
            session_id: None,
            cancellation_reason: None,
            reason: "peer_closed",
        }
    }
}

impl Drop for SocketLifetime {
    fn drop(&mut self) {
        OPEN_SOCKETS[self.kind as usize].fetch_sub(1, Relaxed);
        let kind = self.kind.name();
        let close_reason = self
            .cancellation_reason
            .as_ref()
            .and_then(|reason| reason.get())
            .copied()
            .unwrap_or(self.reason);
        let reason = if SHUTTING_DOWN.load(Relaxed)
            && matches!(
                close_reason,
                "peer_closed" | "client_reset" | "transport_error" | "server_closed"
            ) {
            "server_shutdown"
        } else {
            close_reason
        };
        *WINDOW
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .disconnects
            .entry((kind, reason))
            .or_default() += 1;
        tracing::debug!(
            socket_kind = kind,
            reason,
            session_id = self.session_id.map(tracing::field::display),
            connected_for_s = self.started.elapsed().as_secs_f64(),
            "websocket disconnected"
        );
    }
}

pub(crate) fn open_sockets() -> [(&'static str, u64); 4] {
    [
        SocketKind::Client,
        SocketKind::Session,
        SocketKind::Launcher,
        SocketKind::Proxy,
    ]
    .map(|kind| (kind.name(), OPEN_SOCKETS[kind as usize].load(Relaxed)))
}

pub(crate) fn flush_disconnects() {
    let disconnects = std::mem::take(
        &mut WINDOW
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .disconnects,
    );
    log_disconnects(disconnects);
}

fn log_disconnects(disconnects: BTreeMap<(&'static str, &'static str), u64>) {
    for ((socket_kind, reason), disconnects) in disconnects {
        tracing::info!(
            socket_kind,
            reason,
            disconnects,
            "websocket disconnect roll-up"
        );
    }
}

pub(crate) async fn snapshot(state: std::sync::Arc<crate::AppState>) {
    let window = std::mem::take(
        &mut *WINDOW
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    let pool = state.db_pool.state();
    let rank = window.requests.saturating_mul(95).div_ceil(100);
    let mut cumulative = 0;
    let p95 = window.latency.iter().position(|bucket| {
        cumulative += bucket;
        cumulative >= rank
    });
    let p95_ms = p95
        .and_then(|index| LATENCY_MS.get(index))
        .copied()
        .filter(|_| rank != 0);
    let p95_overflow = p95 == Some(LATENCY_MS.len());
    let (rss_bytes, heap_bytes) = memory();
    let [(_, client_sockets), (_, session_sockets), (_, launcher_sockets), (_, proxy_sockets)] =
        open_sockets();
    tracing::info!(
        db_pool_size = pool.connections,
        db_pool_idle = pool.idle_connections,
        db_pool_in_use = pool.connections.saturating_sub(pool.idle_connections),
        db_pool_capacity = state.db_pool.max_size(),
        db_pool_pending_checkouts = state.db_pool.pending_checkouts(),
        db_pool_timeouts = POOL_TIMEOUTS.swap(0, Relaxed),
        client_sockets,
        session_sockets,
        launcher_sockets,
        proxy_sockets,
        requests = window.requests,
        responses_5xx = window.errors,
        request_p95_ms_upper_bound = p95_ms,
        request_p95_overflow = p95_overflow,
        rss_bytes,
        heap_bytes,
        retention_last_run_unix_s = RETENTION_LAST_RUN.load(Relaxed),
        archive_last_run_unix_s = ARCHIVE_LAST_RUN.load(Relaxed),
        "portal health snapshot"
    );
    log_disconnects(window.disconnects);
}

#[cfg(target_os = "linux")]
fn memory() -> (Option<u64>, Option<u64>) {
    let rss = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let value = status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))?;
            value
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        });
    let heap = tikv_jemalloc_ctl::epoch::advance().ok().and_then(|_| {
        tikv_jemalloc_ctl::stats::allocated::read()
            .ok()
            .map(|value| value as u64)
    });
    (rss, heap)
}

#[cfg(not(target_os = "linux"))]
fn memory() -> (Option<u64>, Option<u64>) {
    (None, None)
}
