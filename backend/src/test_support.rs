//! Test-only DB support: one process-wide connection pool shared by every
//! DB-gated unit test.
//!
//! WHY a shared pool: each `#[cfg(test)]` module used to build its own r2d2
//! pool per test (via `create_pool()` / `Pool::builder()`). Under the full
//! parallel `cargo test -p backend` run, dozens of those pools exist at once
//! and each opens several Postgres connections, so the suite blew past
//! Postgres `max_connections` (~100 in `docker-compose.test.yml`). DB-gated
//! tests then intermittently panicked while checking out a connection (they
//! passed in isolation / with `--test-threads=1`). A single, small, shared
//! pool built once keeps total connections bounded regardless of test
//! parallelism.

use std::sync::OnceLock;
use std::time::Duration;

use diesel::pg::PgConnection;
use diesel::prelude::*;
use diesel::r2d2::{ConnectionManager, Pool};
use tower_cookies::Key;
use uuid::Uuid;

use crate::models::{JsonVec, NewSessionWithId, NewUser, Session, User};

use crate::config::MobileAppLinksConfig;
use crate::db::DbPool;
use crate::handlers::images::ImageStore;
use crate::handlers::websocket::SessionManager;
use crate::AppState;

/// Build the canonical test [`AppState`] wired to `pool`.
///
/// WHY this exists: every DB-gated test module used to hand-write the full
/// ~20-field `AppState { .. }` literal (unit tests in `auth.rs` /
/// `handlers/auth.rs`, plus the integration harness in `tests/harness.rs`).
/// That made **every new `AppState` field a change to every one of those
/// literals** — during the push work three fields landed in a single day
/// (`notifications`, `vapid_public_key`, and the VAPID transport rework), and
/// each meant editing four identical literals plus eating the resulting rebase
/// conflicts across parallel PRs. Centralizing construction here means a new
/// field is one default in one place; call sites that don't care never change.
///
/// The defaults are the canonical *unit-test* configuration (dev mode off, no
/// OAuth, a tiny in-memory image store, every optional `None`). Call sites that
/// need something different mutate the returned struct before `Arc`-wrapping —
/// e.g. `let mut s = test_app_state(pool); s.dev_mode = true;`. That direct-
/// mutation override is deliberate: it needs no builder scaffolding and, unlike
/// a literal, names only the fields a given test actually cares about.
pub fn test_app_state(pool: DbPool) -> AppState {
    let session_manager = SessionManager::new();
    AppState {
        secrets: std::sync::Arc::new(crate::secrets::SecretsService::disabled()),
        browser_redaction: Default::default(),
        dev_mode: false,
        managed_human_checkpoints: false,
        db_pool: pool,
        forward_http_client: crate::handlers::forward_client::ForwardHttpClient::new(
            session_manager.clone(),
        ),
        session_manager,
        oauth: crate::config::OAuthProviders::default(),
        stt: None,
        max_audio_mb: 25,
        device_flow_store: None,
        public_url: "http://localhost:3000".to_string(),
        cookie_key: Key::generate(),
        jwt_secret: "test-secret-key-at-least-32-bytes".to_string(),
        app_title: "Agent Portal Test".to_string(),
        splash_text: None,
        allowed_email_domain: None,
        allowed_emails: None,
        message_retention_count: 100,
        message_retention_days: 30,
        audit_retention_days: Some(365),
        session_max_age_days: 14,
        max_image_mb: 10,
        image_store: ImageStore::new(1024 * 1024, Duration::from_secs(60)),
        max_video_mb: 100,
        media_store: crate::handlers::media_store::MediaStore::new(
            std::env::temp_dir().join(format!("agent-portal-media-test-{}", uuid::Uuid::new_v4())),
            1024 * 1024,
            Duration::from_secs(60),
        )
        .expect("create test media store"),
        forward_domain: None,
        archive: None,
        notifications: crate::push::channel().0,
        push_transport: std::sync::Arc::new(crate::push::ConfiguredTransport::Log(
            crate::push::LogTransport,
        )),
        vapid_public_key: None,
        mobile_app_links: MobileAppLinksConfig::default(),
    }
}

/// Max connections the shared test pool may open.
///
/// Sized to sit in the sweet spot between two failure modes:
/// - **Too many** (the old per-test pools): dozens of pools × ~10 conns each
///   blew past Postgres `max_connections` (100 in `docker-compose.test.yml`).
/// - **Too few**: a single tiny pool starves the highly parallel suite. The
///   default `cargo test` parallelism is the CPU count (80 on CI-class hosts),
///   and several DB-gated tests hold one connection for the whole test body
///   while the handler under test checks out a *second* one — so each such
///   test needs 2 connections at once. Undersizing the pool deadlocks those
///   tests until r2d2's 30s checkout timeout fires, then they panic.
///
/// 48 comfortably covers every DB-gated test running its 2-connection pattern
/// concurrently while staying well under Postgres `max_connections`.
const TEST_POOL_MAX_SIZE: u32 = 48;

/// Returns a clone of the process-wide test pool, or `None` when `DATABASE_URL`
/// is unset (DB-gated tests skip in that case, keeping CI green without a DB).
///
/// The pool is built exactly once via [`OnceLock`] and migrations run once
/// against it; `OnceLock::get_or_init` serializes that init, subsuming the old
/// per-module `DB_SETUP_LOCK` migrate guard. `DbPool` is an r2d2 handle whose
/// clones share the underlying connection pool, so every caller draws from the
/// same bounded set of connections — see the module docs for why that matters.
pub fn shared_pool() -> Option<DbPool> {
    if std::env::var("DATABASE_URL").is_err() {
        assert!(
            std::env::var("REQUIRE_DB_TESTS").as_deref() != Ok("1"),
            "DATABASE_URL must be set when REQUIRE_DB_TESTS=1"
        );
        eprintln!("DATABASE_URL not set, skipping DB-backed test");
        return None;
    }

    static POOL: OnceLock<DbPool> = OnceLock::new();
    let pool = POOL.get_or_init(|| {
        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL set");
        let manager = ConnectionManager::<PgConnection>::new(database_url);
        let pool: DbPool = Pool::builder()
            .max_size(TEST_POOL_MAX_SIZE)
            .build(manager)
            .expect("build shared test DB pool")
            .into();
        crate::db::run_migrations_logged(&pool).expect("run migrations for shared test pool");
        pool
    });
    Some(pool.clone())
}

/// Insert a throwaway user and return the persisted row.
///
/// Consolidates the near-identical `make_user` helpers that several handler
/// test modules each defined (#924). `label` only disambiguates the generated
/// email/name in logs — a fresh UUID keeps the row unique regardless — so
/// tests that don't care can pass any short tag.
///
/// Takes a bare `&mut PgConnection` so it works with both a pooled connection
/// and a direct one; call sites pass `&mut pool.get().unwrap()`.
pub fn insert_user(conn: &mut PgConnection, label: &str) -> User {
    use crate::schema::users;
    let nonce = Uuid::new_v4();
    diesel::insert_into(users::table)
        .values(&NewUser {
            email: format!("test_{label}_{nonce}@example.invalid"),
            name: Some(format!("Test {label}")),
            avatar_url: None,
        })
        .get_result::<User>(conn)
        .expect("insert test user")
}

/// Insert a throwaway session owned by `user_id` and return the persisted row.
///
/// Consolidates the near-identical `NewSessionWithId` literals + inserts that
/// every DB-gated test module hand-wrote (the same class of duplication
/// `insert_user` removed for users in #924). The defaults are what those
/// literals all agreed on: `Active` status, `/tmp` working directory,
/// `test-host` hostname, `claude` agent type, empty `claude_args`, everything
/// else `None`/`false`. `session_key` is the fresh session id, so rows stay
/// unique even when `session_name` repeats across parallel tests
/// (`session_name` itself is not unique — only `session_key` is).
///
/// Takes a bare `&mut PgConnection` like `insert_user`, so it works with both
/// a pooled and a direct connection. Tests needing non-default columns (a
/// `Disconnected` status, a launcher version, ...) insert here then apply a
/// follow-up `diesel::update` — the insert-then-update shape
/// `archive_pending_sessions_db_tests` already used for timestamps.
pub fn insert_session(conn: &mut PgConnection, user_id: Uuid, session_name: &str) -> Session {
    use crate::schema::sessions;
    let id = Uuid::new_v4();
    diesel::insert_into(sessions::table)
        .values(&NewSessionWithId {
            id,
            user_id,
            session_name: session_name.to_string(),
            session_key: id.to_string(),
            working_directory: "/tmp".to_string(),
            status: shared::SessionStatus::Active.as_str().to_string(),
            git_branch: None,
            client_version: None,
            hostname: "test-host".to_string(),
            launcher_id: None,
            agent_type: "claude".to_string(),
            repo_url: None,
            scheduled_task_id: None,
            paused: false,
            claude_args: JsonVec::default(),
            launcher_version: None,
        })
        .get_result::<Session>(conn)
        .expect("insert test session")
}

/// Complete a simulated History preflight for router integration tests.
pub fn reply_history_restore(state: &AppState, request_id: Uuid, result: Result<String, String>) {
    state.session_manager.complete_launcher_request(
        crate::handlers::websocket::LauncherRpcKind::Agent,
        request_id,
        shared::LauncherToServer::CheckHistoryRestoreResult { request_id, result },
    );
}

#[cfg(test)]
pub(crate) fn historical_clock_draft(
    user_id: Uuid,
) -> crate::db::session_lifecycle::DesiredSessionDraft {
    crate::db::session_lifecycle::DesiredSessionDraft {
        session_id: Uuid::new_v4(),
        user_id,
        working_directory: "/test/history".into(),
        session_name: "Clock restoration".into(),
        hostname: "test-host".into(),
        launcher_id: None,
        client_version: None,
        launcher_version: None,
        agent_type: shared::AgentType::Codex,
        claude_args: vec![],
        forked_from_session_id: None,
        fork_point_turn_id: None,
        fork_create_worktree: false,
    }
}

#[cfg(test)]
pub(crate) fn historical_clock_lines() -> Vec<archive_format::ArchiveMessageLine> {
    let archived = chrono::DateTime::from_timestamp(1_600_000_000, 0).unwrap();
    let native = chrono::DateTime::from_timestamp(1_500_000_000, 0).unwrap();
    [None, Some(native)]
        .into_iter()
        .enumerate()
        .map(|(index, original)| archive_format::ArchiveMessageLine {
            source_created_at: original,
            id: Uuid::new_v4(),
            role: "user".into(),
            created_at: archived.naive_utc() + chrono::Duration::seconds(index as i64),
            agent_type: "codex".into(),
            content: serde_json::Value::String(if index == 0 { "first" } else { "second" }.into()),
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn assert_historical_clocks(
    conn: &mut PgConnection,
    session_id: Uuid,
) -> diesel::QueryResult<()> {
    use crate::schema::messages;
    let rows: Vec<crate::models::Message> = messages::table
        .filter(messages::session_id.eq(session_id))
        .order((messages::created_at.asc(), messages::id.asc()))
        .load(conn)?;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        (rows[0].content.as_str(), rows[1].content.as_str()),
        ("first", "second")
    );
    assert!(
        rows.windows(2)
            .all(|pair| pair[0].created_at < pair[1].created_at),
        "strict replay cursors require distinct ingestion times"
    );
    let fixture = historical_clock_lines();
    assert_eq!(rows[0].source_created_at, Some(fixture[0].created_at));
    assert_eq!(
        rows[1].source_created_at,
        Some(fixture[1].source_created_at.unwrap().naive_utc())
    );
    assert!(rows[0].created_at > fixture[0].created_at + chrono::Duration::days(365));
    assert!(
        rows[2].source_created_at.is_none(),
        "fresh restore notice has no original clock"
    );
    let meta = rows[0].portal_meta(None);
    assert_eq!(meta.created_at, Some(rows[0].created_at_iso()));
    assert_ne!(
        shared::created_at_iso(Some(&meta)),
        shared::display_at_iso(Some(&meta))
    );
    crate::handlers::retention::delete_old_messages(
        conn,
        crate::handlers::retention::RetentionConfig::new(2000, 30),
        1000,
        &std::collections::HashSet::new(),
    )?;
    assert_eq!(messages::table.filter(messages::session_id.eq(session_id)).count().get_result::<i64>(conn)?, 3,
        "old originals must not immediately expire a newly restored transcript when archiving is disabled");
    Ok(())
}
