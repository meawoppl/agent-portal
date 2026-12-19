//! The archive, retention and age sweeps operate on the same durable records.
//! Serialize local ticks before trying the cluster lock so tasks that wake on
//! the same interval in this process each get a chance to run.
use diesel::{Connection, PgConnection, RunQueryDsl};

#[derive(diesel::QueryableByName)]
struct Verdict {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    acquired: bool,
}

fn try_lock(database_url: &str) -> anyhow::Result<Option<PgConnection>> {
    // A dedicated connection returns the lock automatically on drop or crash.
    // Holding a pool slot here would deadlock a worker using a size-one pool.
    let mut conn = PgConnection::establish(database_url)?;
    let result = diesel::sql_query("SELECT pg_try_advisory_lock(1095782477, 1) AS acquired")
        .get_result::<Verdict>(&mut conn)?;
    Ok(result.acquired.then_some(conn))
}

pub(super) async fn cluster_guard() -> anyhow::Result<Option<PgConnection>> {
    tokio::task::spawn_blocking(|| try_lock(&std::env::var("DATABASE_URL")?)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competing_sweep_retries_after_previous_connection_closes() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let first = try_lock(&url).unwrap().unwrap();
        assert!(try_lock(&url).unwrap().is_none());
        drop(first);
        assert!(try_lock(&url).unwrap().is_some());
    }
}
