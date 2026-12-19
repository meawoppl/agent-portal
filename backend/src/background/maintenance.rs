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
#[allow(clippy::unwrap_used)]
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

    #[tokio::test]
    async fn shutdown_waits_for_active_tick_and_does_not_start_another() {
        use std::sync::Arc;
        use tokio::sync::{mpsc, Notify};
        let mut maintenance = super::super::Maintenance::default();
        let (tx, mut entered) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        super::super::spawn_periodic(
            &mut maintenance,
            "test tick",
            std::time::Duration::from_millis(1),
            release.clone(),
            move |release| {
                let tx = tx.clone();
                async move {
                    tx.send(()).unwrap();
                    release.notified().await;
                }
            },
        );
        entered.recv().await.unwrap();
        maintenance.token().cancel();
        let mut drain = Box::pin(maintenance.drain());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(5), &mut drain)
                .await
                .is_err()
        );
        release.notify_one();
        drain.await;
        assert!(entered.recv().await.is_none());
    }
}
