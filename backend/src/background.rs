//! Background maintenance tasks: periodic cleanup loops and the one-shot
//! stale-session sweep that runs after the proxy reconnect grace period.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::AppState;

mod archive;
mod liveness;
mod maintenance;
mod retention;
mod session_attention;
mod session_lists;
mod spend;

#[cfg(test)]
use archive::archive_retention_candidates;
pub(crate) use archive::ensure_session_archived;
pub use archive::{archive_pending_sessions, run_archive_sweep};
#[cfg(test)]
pub(crate) use archive::{is_archive_fresh, load_archive_eligible};
#[cfg(test)]
pub(crate) use liveness::{reconcile_live_candidates, sweep_stale_active_sessions};
pub use liveness::{reconcile_session_status, run_liveness_sweep, spawn_stale_session_cleanup};
pub use retention::{
    purge_expired_device_codes, run_expired_token_cleanup, run_retention_cleanup,
    run_session_age_cleanup,
};
pub use session_attention::watch_session_attention;
pub use session_lists::watch_session_lists;
pub use spend::broadcast_user_spend_updates;

#[derive(Default)]
pub struct Maintenance {
    cancel: tokio_util::sync::CancellationToken,
    sweep_lane: Arc<tokio::sync::Mutex<()>>,
    tasks: tokio::task::JoinSet<()>,
}

impl Maintenance {
    pub fn token(&self) -> tokio_util::sync::CancellationToken {
        self.cancel.clone()
    }

    pub async fn drain(&mut self) {
        self.cancel.cancel();
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "Maintenance worker failed");
            }
        }
    }
}

/// Run maintenance that can archive or delete session history under one
/// database-scoped lock, independent of in-memory session ownership.
pub fn spawn_cluster_sweep<F, Fut>(
    maintenance: &mut Maintenance,
    name: &str,
    period: Duration,
    state: Arc<AppState>,
    f: F,
) where
    F: Fn(Arc<AppState>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let lane = maintenance.sweep_lane.clone();
    let cancel = maintenance.token();
    let f = Arc::new(f);
    spawn_periodic(maintenance, name, period, state, move |state| {
        let (lane, cancel, f) = (lane.clone(), cancel.clone(), f.clone());
        async move {
            let _local = tokio::select! { biased; _ = cancel.cancelled() => return, guard = lane.lock() => guard };
            match maintenance::cluster_guard().await {
                Ok(Some(_lock)) if !cancel.is_cancelled() => f(state).await,
                Ok(_) => {}
                Err(e) => tracing::error!(%e, "Could not acquire maintenance sweep lock"),
            }
        }
    });
}

/// Spawn a tokio task that runs `f` on a fixed interval forever.
///
/// `name` is the human-readable task description used in the startup log
/// line (`"Started {name}"`).
pub fn spawn_periodic<S, F, Fut>(
    maintenance: &mut Maintenance,
    name: &str,
    period: Duration,
    state: Arc<S>,
    f: F,
) where
    S: Send + Sync + 'static,
    F: Fn(Arc<S>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let name = name.to_string();
    tracing::info!("Started {name}");
    let cancel = maintenance.token();
    maintenance.tasks.spawn(async move {
        let mut interval = tokio::time::interval(period);
        loop {
            tokio::select! { biased; _ = cancel.cancelled() => break, _ = interval.tick() => {} }
            // Keep the supervisor alive after a tick panics, while retaining
            // ownership of the future for the entire shutdown deadline.
            use futures_util::FutureExt;
            if std::panic::AssertUnwindSafe(async { f(state.clone()).await })
                .catch_unwind()
                .await
                .is_err()
            {
                tracing::error!("Background task '{name}' tick panicked");
            }
        }
    });
}

#[cfg(test)]
mod background_decision_tests;

#[cfg(test)]
mod archive_pending_sessions_db_tests;

#[cfg(test)]
mod retention_archive_hold_tests;

#[cfg(test)]
mod stale_sweep_race_tests;
