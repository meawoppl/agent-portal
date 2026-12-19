//! Agent Portal backend.
//!
//! This is a lib + thin bin: the binary (`main.rs`) just calls [`run`]. Exposing
//! the crate as a library lets integration tests (`backend/tests/`) construct an
//! [`AppState`] and drive [`routes::build_router`] against a real server +
//! Postgres (#1209 item 1, the E2E WS/protocol harness).

pub mod archive;
pub mod audit;
pub mod auth;
pub mod background;
pub mod config;
pub mod db;
pub mod errors;
pub mod handlers;
pub mod heap_profile;
pub mod jwt;
pub(crate) mod lane_summaries;
pub mod lifecycle;
pub mod log_context;
mod log_format;
pub mod markers;
pub mod models;
pub(crate) mod operational_metrics;
pub mod push;
pub mod routes;
pub mod scheduled_runs;
pub mod schema;
pub mod secrets;
pub mod service_stats;

// Visible to the crate's own `#[cfg(test)]` modules AND to the separate
// integration-test binaries (e.g. `tests/harness.rs`), which link the lib
// *without* `cfg(test)`. The `test-support` feature is enabled only via the
// crate's self dev-dependency in `Cargo.toml`, so this module is never
// compiled into `cargo build`/release binaries.
// `expect`/`unwrap` inside are fixture setup: a failed insert, pool build,
// or migration must fail the test loudly, and this module never ships in
// release binaries (see the `cfg` gate above).
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod migration_tests;

use crate::db::DbPool;
use crate::handlers::device_flow::DeviceFlowStore;
use clap::Parser;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tower_cookies::Key;

use handlers::websocket::SessionManager;

pub use crate::config::{OAuthClient, OAuthProviders};

#[derive(Parser, Debug, Clone)]
#[command(name = "agent-portal-backend")]
#[command(about = "Agent Portal backend server")]
#[command(
    after_help = "Source & issues: https://github.com/meawoppl/agent-portal\n  \
                  Report bugs / file issues: https://github.com/meawoppl/agent-portal/issues"
)]
struct Args {
    /// Enable development mode (bypasses OAuth, creates test user)
    #[arg(long)]
    dev_mode: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub secrets: Arc<secrets::SecretsService>,
    pub(crate) browser_redaction: handlers::websocket::browser_redaction::BrowserRedaction,
    pub dev_mode: bool,
    pub managed_human_checkpoints: bool,
    pub db_pool: DbPool,
    pub session_manager: SessionManager,
    /// HTTP/1.1 connection pool over session port-forward tunnels.
    pub(crate) forward_http_client: handlers::forward_client::ForwardHttpClient,
    pub oauth: OAuthProviders,
    pub device_flow_store: Option<DeviceFlowStore>,
    pub public_url: String,
    pub cookie_key: Key,
    pub jwt_secret: String,
    pub app_title: String,
    pub splash_text: Option<String>,
    /// Allowed email domain (e.g., "company.com")
    pub allowed_email_domain: Option<String>,
    /// Allowed email addresses (comma-separated in env var)
    pub allowed_emails: Option<Vec<String>>,
    /// Maximum messages to keep per session (default: 100)
    pub message_retention_count: i64,
    /// Days to retain messages before deletion (default: 30, 0 = disabled)
    pub message_retention_days: u32,
    pub audit_retention_days: Option<u32>,
    /// Days to keep sessions before auto-deletion (default: 14, 0 = disabled)
    pub session_max_age_days: u32,
    /// Maximum image size in MB that proxies should inline (default: 10)
    pub max_image_mb: u32,
    /// In-memory image store for serving images via HTTP instead of WebSocket
    pub image_store: handlers::images::ImageStore,
    /// Per-file cap (MB) for videos shown via `agent-portal show`.
    pub max_video_mb: u32,
    /// Disk-backed store for serving videos shown via `agent-portal show`.
    pub media_store: handlers::media_store::MediaStore,
    /// Authority under which per-forward subdomains are served
    /// (docs/PORT_FORWARDING.md). `None` = forwarding disabled.
    pub forward_domain: Option<String>,
    /// Long-term session archive runtime (#1258). `None` = disabled.
    pub archive: Option<Arc<archive::ArchiveRuntime>>,
    /// Non-blocking handle for emitting push notification events
    /// (mobile-apps plan §8). Drained by the dispatcher task spawned in
    /// [`run`]; hooks call `notifications.emit(..)`.
    pub notifications: push::NotificationSender,
    pub push_transport: Arc<push::ConfiguredTransport>,
    /// VAPID application-server public key served to Web Push clients
    /// (`GET /api/push/vapid-key`). Normal startup always resolves an identity;
    /// tests can leave it absent to exercise the unavailable response.
    pub vapid_public_key: Option<String>,
    /// Native mobile app-link association payload configuration.
    pub mobile_app_links: config::MobileAppLinksConfig,
    /// Configured speech-to-text provider. `None` = the browser's Web Speech
    /// API remains the only voice path (see `stt`).
    pub stt: Option<portal_stt::SttProvider>,
    /// Per-recording cap (MB) for `POST /api/stt/transcribe`.
    pub max_audio_mb: u32,
}

impl AppState {
    /// Check out a database connection from the pool, mapping pool errors to
    /// [`AppError::DbPool`](crate::errors::AppError::DbPool).
    pub fn conn(&self) -> Result<db::DbConnection, crate::errors::AppError> {
        Ok(self.db_pool.get()?)
    }

    /// Run synchronous Diesel work on Tokio's blocking pool and return owned data.
    pub(crate) async fn with_db<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut db::DbConnection) -> Result<T, crate::errors::AppError>
            + Send
            + 'static,
    ) -> Result<T, crate::errors::AppError> {
        let pool = self.db_pool.clone();
        // Admit at most one blocking task per pool slot, including tasks
        // waiting for work from legacy synchronous callers to release a slot.
        let permit = pool
            .async_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                crate::errors::AppError::ServiceUnavailable("Database work unavailable")
            })?;
        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| {
                let mut conn = pool.get()?;
                operation(&mut conn)
            })
        })
        .await
        .map_err(|error| {
            crate::errors::AppError::Internal(format!("database task failed: {error}"))
        })?
    }
}

/// Run the backend server: parse args, build state, serve with graceful
/// shutdown. The binary entry point is a thin wrapper around this.
pub async fn run() -> anyhow::Result<()> {
    shared::build_info::register(BUILD_INFO)
        .map_err(|_| anyhow::anyhow!("Conflicting process build identity"))?;
    // Parse CLI arguments
    let args = Args::parse();

    dotenvy::dotenv().ok();
    log_format::init();

    if args.dev_mode {
        tracing::warn!("🚧 DEV MODE ENABLED - OAuth is bypassed, test user will be used");
    }

    // Validate signing keys and other server configuration before mutating
    // durable state or starting background workers.
    let config = config::ServerConfig::from_env(args.dev_mode)?;

    // Create database pool and run pending migrations automatically
    let pool = db::create_pool()?;
    db::run_migrations_logged(&pool)?;

    // Create device flow store
    let device_flow_store = handlers::device_flow::DeviceFlowStore::default();

    // Build every configured login provider (none in dev mode; outside dev
    // mode at least one is required, enforced by `from_env`).
    let oauth = config::OAuthProviders::from_env(args.dev_mode)?;

    // Heap-profile capture is opt-in; parsed here so a bad value fails startup.
    heap_profile::spawn(heap_profile::HeapProfileConfig::from_env()?);

    // Speech-to-text is opt-in; `None` leaves voice on the browser path.
    let stt = portal_stt::SttProvider::from_env()?;
    match &stt {
        Some(provider) => tracing::info!("Speech-to-text provider: {}", provider.key()),
        None => tracing::info!("Speech-to-text: disabled (browser Web Speech API)"),
    }

    // Create test user in dev mode
    if args.dev_mode {
        db::seed_dev_user(&pool)?;
    }

    // Create session manager for WebSocket connections
    let session_manager = SessionManager::new();

    // Push-notification channel (mobile-apps plan §8): the sender lives on
    // AppState and is threaded into the event hooks; the receiver is drained by
    // the dispatcher task spawned once AppState exists (below).
    let (notifications, notification_rx) = push::channel();

    // Mark sessions whose proxies do not reconnect within the grace period.
    // The sweep emits SessionDisconnected candidates; dispatch only alerts
    // for unfinished work which has not already notified for the same input.
    let mut maintenance = background::Maintenance::default();
    background::spawn_stale_session_cleanup(
        &mut maintenance,
        pool.clone(),
        session_manager.clone(),
        notifications.clone(),
    );

    let vapid = push::vapid::resolve(
        &mut *pool.get()?,
        config.vapid_private_key.as_deref(),
        config.vapid_public_key.as_deref(),
    )?;
    let push_transport = Arc::new(push::ConfiguredTransport::from_config(
        Some(vapid.private_key),
        config.native_push,
    )?);

    let secrets = Arc::new(secrets::SecretsService::from_env()?);
    // Create app state
    let forward_http_client =
        handlers::forward_client::ForwardHttpClient::new(session_manager.clone());
    let app_state = Arc::new(AppState {
        secrets: secrets.clone(),
        browser_redaction: Default::default(),
        dev_mode: args.dev_mode,
        managed_human_checkpoints: config.managed_human_checkpoints,
        db_pool: pool,
        session_manager,
        forward_http_client,
        oauth,
        stt,
        device_flow_store: Some(device_flow_store),
        public_url: config.public_url,
        cookie_key: config.cookie_key,
        jwt_secret: config.jwt_secret,
        app_title: config.app_title,
        splash_text: config.splash_text,
        allowed_email_domain: config.allowed_email_domain,
        allowed_emails: config.allowed_emails,
        message_retention_count: config.message_retention_count,
        message_retention_days: config.message_retention_days,
        audit_retention_days: config.audit_retention_days,
        session_max_age_days: config.session_max_age_days,
        max_image_mb: config.max_image_mb,
        max_audio_mb: config.max_audio_mb,
        image_store: handlers::images::ImageStore::new(
            config.image_store_max_bytes,
            config.image_store_ttl,
        ),
        max_video_mb: config.max_video_mb,
        media_store: handlers::media_store::MediaStore::new(
            std::env::temp_dir().join("agent-portal-media"),
            config.media_store_max_bytes,
            config.image_store_ttl,
        )
        .map_err(|e| anyhow::anyhow!("failed to init media store: {e}"))?,
        forward_domain: config.forward_domain,
        archive: match config.archive {
            Some(cfg) => Some(Arc::new(
                archive::ArchiveRuntime::new(cfg).map_err(|e| anyhow::anyhow!(e))?,
            )),
            None => None,
        },
        notifications,
        push_transport: push_transport.clone(),
        vapid_public_key: Some(vapid.public_key),
        mobile_app_links: config.mobile_app_links,
    });
    secrets::expunge::spawn_worker(app_state.clone());
    let secrets_refresh = secrets.clone();
    let secrets_pool = app_state.db_pool.clone();
    tokio::spawn(async move {
        let mut failed = false;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let next_failed = secrets_refresh
                .refresh_redaction(&secrets_pool)
                .await
                .is_err();
            if next_failed && !failed {
                tracing::warn!("{} Secrets redaction refresh unavailable; generation-gated operations fail closed", crate::markers::SECRETS_REDACTION_REFRESH_FAILED);
            }
            failed = next_failed;
        }
    });

    // Drain notification events and dispatch pushes (mobile-apps plan §8.2).
    push::spawn_dispatcher(app_state.clone(), notification_rx, push_transport);

    background::spawn_periodic(
        &mut maintenance,
        "operational health snapshot",
        Duration::from_secs(60),
        app_state.clone(),
        operational_metrics::snapshot,
    );

    // Build our application with routes
    let app = routes::build_router(app_state.clone())?;

    background::spawn_periodic(
        &mut maintenance,
        "secret proposal expiry",
        Duration::from_secs(30),
        app_state.clone(),
        handlers::secrets::deposits::sweep,
    );

    background::spawn_periodic(
        &mut maintenance,
        "audit retention",
        Duration::from_secs(60),
        app_state.clone(),
        audit::sweep,
    );

    // Spawn background maintenance tasks
    background::spawn_periodic(
        &mut maintenance,
        "media store sweep task (every 5 minutes)",
        Duration::from_secs(300),
        app_state.clone(),
        |state| async move {
            state.media_store.sweep();
        },
    );
    background::spawn_periodic(
        &mut maintenance,
        "services monitor broadcast task (every 5 seconds)",
        service_stats::BROADCAST_PERIOD,
        app_state.clone(),
        service_stats::broadcast_service_stats,
    );
    tokio::spawn(background::watch_session_lists(app_state.clone()));
    background::spawn_periodic(
        &mut maintenance,
        "user spend broadcast task (every 30 seconds)",
        Duration::from_secs(30),
        app_state.clone(),
        background::broadcast_user_spend_updates,
    );
    background::spawn_periodic(
        &mut maintenance,
        "device flow cleanup task (every 60 seconds)",
        Duration::from_secs(60),
        app_state.clone(),
        background::purge_expired_device_codes,
    );
    background::spawn_cluster_sweep(
        &mut maintenance,
        "message retention task (every 60 seconds)",
        Duration::from_secs(60),
        app_state.clone(),
        background::run_retention_cleanup,
    );
    // Heal sessions.status against live SessionManager truth so a live session
    // can't stay greyed-out forever after a spurious disconnect write (#1605).
    background::spawn_periodic(
        &mut maintenance,
        "session status reconcile task (every 30 seconds)",
        Duration::from_secs(30),
        app_state.clone(),
        background::reconcile_session_status,
    );
    if app_state.session_max_age_days > 0 {
        background::spawn_cluster_sweep(
            &mut maintenance,
            &format!(
                "session age cleanup task (every hour, max age {} days)",
                app_state.session_max_age_days
            ),
            Duration::from_secs(3600),
            app_state.clone(),
            background::run_session_age_cleanup,
        );
    }
    background::spawn_periodic(
        &mut maintenance,
        "expired proxy token cleanup task (every hour)",
        Duration::from_secs(3600),
        app_state.clone(),
        background::run_expired_token_cleanup,
    );
    background::spawn_periodic(
        &mut maintenance,
        "connection liveness sweep (every 30 seconds)",
        Duration::from_secs(handlers::websocket::LIVENESS_SWEEP_INTERVAL_SECS),
        app_state.clone(),
        background::run_liveness_sweep,
    );
    if let Some(archive) = app_state.archive.as_ref() {
        // Populate the `/api/history` scan cache off the request path. Without
        // this the first person to open history after a deploy pays the full
        // archive scan — an S3 list plus a GET per manifest — before a single
        // row renders.
        archive.warm_scan_cache();
        background::spawn_cluster_sweep(
            &mut maintenance,
            "session archive sweep (every 5 minutes)",
            Duration::from_secs(archive::ARCHIVE_SWEEP_INTERVAL_SECS),
            app_state.clone(),
            background::run_archive_sweep,
        );
    }

    // Run the server with graceful shutdown
    let addr = format!("{}:{}", config.host, config.port);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    lifecycle::log_startup(&app_state, listener.local_addr()?);

    // Serve until a signal, then drain in-flight responses for at most
    // `lifecycle::DRAIN_TIMEOUT`; the runtime stop in `main` bounds the rest.
    let shutdown_state = app_state.clone();
    let maintenance_token = maintenance.token();
    let server = std::future::IntoFuture::into_future(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown_signal(shutdown_state).await;
            maintenance_token.cancel();
        }),
    );
    tokio::select! {
        result = async { let result = server.await; maintenance.drain().await; result } => {
            result?;
            tracing::info!(after_s = lifecycle::since_signal(), "shutdown: HTTP connections drained");
        }
        () = lifecycle::drain_deadline() => {}
    }
    Ok(())
}

/// Handle shutdown signals (SIGTERM, SIGINT) gracefully
/// Broadcasts ServerShutdown message to all clients before returning
async fn shutdown_signal(app_state: Arc<AppState>) {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!("failed to install Ctrl+C handler: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                let _ = sig.recv().await;
            }
            Err(e) => tracing::warn!("failed to install SIGTERM handler: {e}"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let signal = tokio::select! {
        _ = ctrl_c => "SIGINT",
        _ = terminate => "SIGTERM",
    };
    lifecycle::signal_received(signal);
    operational_metrics::begin_shutdown();

    app_state
        .session_manager
        .broadcast_shutdown("Server is restarting".to_string(), 1000);
    // Give clients a moment to receive the notice before connections drain.
    tokio::time::sleep(lifecycle::CLIENT_NOTICE_GRACE).await;
    tracing::info!(
        after_s = lifecycle::since_signal(),
        "shutdown: clients notified; draining HTTP connections"
    );
}

/// Identity of this compiled artifact, independent of reusable libraries.
pub const BUILD_INFO: shared::build_info::BuildInfo = shared::build_info!();
