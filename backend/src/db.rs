pub mod jsonb;
pub(crate) mod launch_receipts;
pub(crate) mod session_lifecycle;

use anyhow::{Context, Result};
use diesel::pg::PgConnection;
use diesel::prelude::*;
use diesel::r2d2::{self, ConnectionManager, Pool, PooledConnection};
use diesel::sql_types::{BigInt, Double};
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use std::collections::HashMap;
use std::env;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::schema;

type RawPool = Pool<ConnectionManager<PgConnection>>;

#[derive(Clone)]
pub struct DbPool {
    pool: RawPool,
    pending_checkouts: Arc<AtomicUsize>,
    async_slots: Arc<tokio::sync::Semaphore>,
}

impl From<RawPool> for DbPool {
    fn from(pool: RawPool) -> Self {
        let async_slots = Arc::new(tokio::sync::Semaphore::new(pool.max_size() as usize));
        Self {
            pool,
            pending_checkouts: Arc::default(),
            async_slots,
        }
    }
}

struct PendingCheckout<'a>(&'a AtomicUsize);

impl Drop for PendingCheckout<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl DbPool {
    /// Admit blocking jobs before entering Tokio's blocking pool. The job
    /// owns its permit until it exits, even when its caller is cancelled.
    pub(crate) async fn run_db_work<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, crate::errors::AppError> {
        let permit = self
            .async_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                crate::errors::AppError::ServiceUnavailable("Database work unavailable")
            })?;
        let span = tracing::Span::current();
        let peer = crate::log_context::peer_ip();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| crate::log_context::with_request_peer_sync(peer, operation))
        })
        .await
        .map_err(|error| {
            crate::errors::AppError::Internal(format!("database task failed: {error}"))
        })
    }

    pub fn get(&self) -> Result<DbConnection, r2d2::PoolError> {
        self.get_timeout(self.pool.connection_timeout())
    }

    pub fn get_timeout(&self, timeout: Duration) -> Result<DbConnection, r2d2::PoolError> {
        self.pending_checkouts.fetch_add(1, Relaxed);
        let _pending = PendingCheckout(&self.pending_checkouts);
        self.pool.get_timeout(timeout)
    }

    pub fn try_get(&self) -> Option<DbConnection> {
        self.pool.try_get()
    }

    pub fn state(&self) -> r2d2::State {
        self.pool.state()
    }

    pub fn max_size(&self) -> u32 {
        self.pool.max_size()
    }

    /// Outstanding blocking checkout calls include both pool wait and validation.
    pub(crate) fn pending_checkouts(&self) -> usize {
        self.pending_checkouts.load(Relaxed)
    }
}

pub type DbConnection = PooledConnection<ConnectionManager<PgConnection>>;

/// Embedded database migrations - compiled into the binary
pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

pub fn create_pool() -> Result<DbPool> {
    let database_url = env::var("DATABASE_URL")
        .map_err(|_| anyhow::anyhow!("DATABASE_URL must be set (PostgreSQL connection string)"))?;

    let manager = ConnectionManager::<PgConnection>::new(database_url);
    let max_size = match env::var("PORTAL_DB_POOL_SIZE") {
        Ok(value) => value
            .parse::<u32>()
            .ok()
            .filter(|size| *size > 0)
            .ok_or_else(|| anyhow::anyhow!("PORTAL_DB_POOL_SIZE must be a positive integer"))?,
        Err(env::VarError::NotPresent) => 32,
        Err(error) => return Err(error.into()),
    };
    let pool = r2d2::Pool::builder()
        .max_size(max_size)
        .min_idle(Some(1))
        .event_handler(Box::new(crate::operational_metrics::PoolEvents))
        .connection_timeout(Duration::from_secs(3))
        .build(manager)
        .map_err(|e| anyhow::anyhow!("Failed to create database connection pool: {e}"))?;

    Ok(pool.into())
}

/// Run pending database migrations
/// Returns the list of migrations that were applied
pub fn run_migrations(pool: &DbPool) -> Result<Vec<String>> {
    let mut conn = pool.get()?;

    let applied: Vec<String> = conn
        .run_pending_migrations(MIGRATIONS)
        .map_err(|e| anyhow::anyhow!("Failed to run migrations: {}", e))?
        .iter()
        .map(|m| m.to_string())
        .collect();

    verify_input_schema(&mut conn)?;

    Ok(applied)
}

/// PostgreSQL resolves the columns even with LIMIT 0. A recorded migration
/// can be missing its DDL after a partial restore, so verify the durable input
/// path before accepting traffic without reading or modifying any user rows.
pub(crate) fn verify_input_schema(conn: &mut PgConnection) -> Result<()> {
    schema::sessions::table
        .select(schema::sessions::input_seq)
        .limit(0)
        .load::<i64>(conn)
        .context("Cannot read sessions.input_seq after migrations; compare the live schema with the input sequencing migration and restore any missing DDL")?;
    schema::pending_inputs::table
        .limit(0)
        .load::<crate::models::PendingInput>(conn)
        .context("Cannot read pending_inputs after migrations; compare the live schema with the pending input migrations and restore any missing DDL")?;
    Ok(())
}

/// Run pending database migrations, logging each applied migration.
pub fn run_migrations_logged(pool: &DbPool) -> Result<()> {
    tracing::info!("Running database migrations...");
    match run_migrations(pool) {
        Ok(applied) => {
            if applied.is_empty() {
                tracing::info!("Database is up to date (no pending migrations)");
            } else {
                for migration in &applied {
                    tracing::info!("Applied migration: {}", migration);
                }
                tracing::info!("Successfully applied {} migration(s)", applied.len());
            }
            Ok(())
        }
        Err(e) => {
            tracing::error!("Failed to run database migrations: {}", e);
            Err(e)
        }
    }
}

/// Create the dev-mode test user if it does not already exist.
pub fn seed_dev_user(pool: &DbPool) -> Result<()> {
    use crate::auth::{dev_user, DEV_USER_EMAIL};
    use crate::models::NewUser;
    use crate::schema::users;

    let mut conn = pool.get()?;
    let test_user = dev_user(&mut conn).optional()?;

    if test_user.is_none() {
        // Dev login resolves by email (see `auth::dev_user`), so this user needs
        // no `user_identities` row — it never goes through a provider.
        let new_user = NewUser {
            email: DEV_USER_EMAIL.to_string(),
            name: Some("Test User".to_string()),
            avatar_url: None,
        };

        diesel::insert_into(users::table)
            .values(&new_user)
            .execute(&mut conn)?;

        tracing::info!("✓ Created test user: {}", DEV_USER_EMAIL);
    }

    Ok(())
}

/// Aggregated usage data for a user (includes both active and deleted sessions)
#[derive(Debug, Default, Clone)]
pub struct UserUsage {
    pub session_count: i64,
    pub cost_usd: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
}

/// Per-user aggregates over the sessions table from a single grouped query.
#[derive(QueryableByName)]
struct UserSessionAgg {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = BigInt)]
    session_count: i64,
    #[diesel(sql_type = Double)]
    cost_usd: f64,
    #[diesel(sql_type = BigInt)]
    input_tokens: i64,
    #[diesel(sql_type = BigInt)]
    output_tokens: i64,
    #[diesel(sql_type = BigInt)]
    cache_creation_tokens: i64,
    #[diesel(sql_type = BigInt)]
    cache_read_tokens: i64,
}

/// Fetch aggregated usage for all users (active sessions + deleted session costs)
/// in two queries: one grouped over sessions, one over deleted_session_costs.
pub fn get_all_user_usage(
    conn: &mut diesel::PgConnection,
) -> std::result::Result<HashMap<Uuid, UserUsage>, diesel::result::Error> {
    let mut usage_by_user: HashMap<Uuid, UserUsage> = HashMap::new();

    // Cost, tokens, and session counts from active sessions, grouped per user
    let session_aggs: Vec<UserSessionAgg> = diesel::sql_query(
        "SELECT user_id, \
         COUNT(*) as session_count, \
         COALESCE(SUM(total_cost_usd), 0.0)::float8 as cost_usd, \
         COALESCE(SUM(input_tokens), 0)::bigint as input_tokens, \
         COALESCE(SUM(output_tokens), 0)::bigint as output_tokens, \
         COALESCE(SUM(cache_creation_tokens), 0)::bigint as cache_creation_tokens, \
         COALESCE(SUM(cache_read_tokens), 0)::bigint as cache_read_tokens \
         FROM sessions GROUP BY user_id",
    )
    .load(conn)?;

    for agg in session_aggs {
        usage_by_user.insert(
            agg.user_id,
            UserUsage {
                session_count: agg.session_count,
                cost_usd: agg.cost_usd,
                input_tokens: agg.input_tokens,
                output_tokens: agg.output_tokens,
                cache_creation_tokens: agg.cache_creation_tokens,
                cache_read_tokens: agg.cache_read_tokens,
            },
        );
    }

    // Usage from deleted sessions (single row per user)
    let deleted_rows: Vec<(Uuid, f64, i64, i64, i64, i64)> = schema::deleted_session_costs::table
        .select((
            schema::deleted_session_costs::user_id,
            schema::deleted_session_costs::cost_usd,
            schema::deleted_session_costs::input_tokens,
            schema::deleted_session_costs::output_tokens,
            schema::deleted_session_costs::cache_creation_tokens,
            schema::deleted_session_costs::cache_read_tokens,
        ))
        .load(conn)?;

    for (user_id, cost_usd, input, output, cache_creation, cache_read) in deleted_rows {
        let entry = usage_by_user.entry(user_id).or_default();
        entry.cost_usd += cost_usd;
        entry.input_tokens += input;
        entry.output_tokens += output;
        entry.cache_creation_tokens += cache_creation;
        entry.cache_read_tokens += cache_read;
    }

    Ok(usage_by_user)
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn cancelled_database_caller_keeps_its_slot_until_worker_exits() {
        let Ok(url) = env::var("DATABASE_URL") else {
            return;
        };
        let pool: DbPool = Pool::builder()
            .max_size(1)
            .build(ConnectionManager::<PgConnection>::new(url))
            .unwrap()
            .into();
        let (entered, first_entered) = oneshot::channel();
        let (release, wait_for_release) = std::sync::mpsc::channel();
        let first_pool = pool.clone();
        let first = tokio::spawn(async move {
            let checkout = first_pool.clone();
            first_pool
                .run_db_work(move || {
                    let mut conn = checkout.get().unwrap();
                    diesel::sql_query("SELECT 1").execute(&mut conn).unwrap();
                    entered.send(()).unwrap();
                    wait_for_release
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), first_entered)
            .await
            .unwrap()
            .unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        let (entered, mut second_entered) = oneshot::channel();
        let second = tokio::spawn(async move {
            let checkout = pool.clone();
            pool.run_db_work(move || {
                entered.send(()).unwrap();
                diesel::sql_query("SELECT 1")
                    .execute(&mut checkout.get().unwrap())
                    .unwrap();
            })
            .await
        });
        // The timer runs on the only async worker while Postgres work is
        // outstanding, and the second closure is still waiting for admission.
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut second_entered)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        second_entered.await.unwrap();
    }
}
