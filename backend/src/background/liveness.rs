//! Startup stale-session sweep, periodic status reconciliation, and connection
//! liveness eviction.

use std::sync::Arc;
use std::time::Duration;

use crate::db::DbPool;
use crate::handlers::websocket::SessionManager;
use crate::schema;
use crate::AppState;

use super::Maintenance;

/// Transition stale `Active` candidates to `Disconnected`, serializing each
/// candidate with `proxy_socket`'s register/disconnect paths via
/// [`crate::db::session_lifecycle::lock_proxy_lifecycle`].
///
/// Acquires the per-session lifecycle stripe *before* checking
/// `manager.is_proxy_connected` and borrowing a DB connection — matching the
/// `lock_proxy_lifecycle(id) -> pool.get() -> SessionManager` lock order in
/// `proxy_socket` so a concurrent re-registration that also writes `Active`
/// cannot be clobbered back to `Disconnected` and pool exhaustion cannot
/// deadlock.
pub(crate) fn sweep_stale_active_sessions(
    pool: &DbPool,
    manager: &SessionManager,
    candidate_ids: &[uuid::Uuid],
) -> Vec<(uuid::Uuid, String)> {
    let mut disconnected = Vec::new();
    for &session_id in candidate_ids {
        let _lifecycle = crate::db::session_lifecycle::lock_proxy_lifecycle(&session_id);
        if manager.is_proxy_connected(&session_id) {
            continue;
        }
        match pool.get() {
            Ok(mut conn) => {
                match crate::db::session_lifecycle::disconnect_if_active(&mut conn, session_id) {
                    Ok(Some(session_name)) => disconnected.push((session_id, session_name)),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!(
                            session_id = %session_id,
                            "Failed to mark stale session as disconnected: {e}"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    session_id = %session_id,
                    "Failed to get DB connection for stale session cleanup: {e}"
                );
            }
        }
    }
    disconnected
}

/// Promote demonstrably-live, unpaused `Disconnected` candidates back to
/// `Active`, serializing each candidate with `proxy_socket` via
/// [`crate::db::session_lifecycle::lock_proxy_lifecycle`] so a concurrent
/// disconnect cannot be overwritten back to `Active`.
pub(crate) fn reconcile_live_candidates(
    pool: &DbPool,
    manager: &SessionManager,
    candidate_ids: &[uuid::Uuid],
) -> usize {
    let mut updated = 0;
    for &session_id in candidate_ids {
        let _lifecycle = crate::db::session_lifecycle::lock_proxy_lifecycle(&session_id);
        if !manager.is_proxy_connected(&session_id) {
            continue;
        }
        match pool.get() {
            Ok(mut conn) => {
                match crate::db::session_lifecycle::reconcile_live_disconnected(
                    &mut conn, session_id,
                ) {
                    Ok(n) => updated += n,
                    Err(e) => {
                        tracing::error!(
                            session_id = %session_id,
                            "session status reconcile failed: {e}"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    session_id = %session_id,
                    "Failed to get DB connection for session status reconcile: {e}"
                );
            }
        }
    }
    updated
}

/// Deferred stale session cleanup: wait for proxies to reconnect before
/// marking unreconnected sessions as disconnected. Without this grace
/// period, a backend restart would immediately hide all sessions from the
/// frontend (which only shows status="active") and users would have to
/// restart launchers to get sessions back.
pub fn spawn_stale_session_cleanup(
    maintenance: &mut Maintenance,
    pool: DbPool,
    manager: SessionManager,
    notifications: crate::push::NotificationSender,
) {
    let cancel = maintenance.token();
    maintenance.tasks.spawn(async move {
        const RECONNECT_GRACE_SECS: u64 = shared::protocol::MAX_RECONNECT_BACKOFF_SECS * 2;
        tracing::info!(
            "Waiting {}s for proxies to reconnect before cleaning stale sessions",
            RECONNECT_GRACE_SECS
        );
        tokio::select! { biased; _ = cancel.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(RECONNECT_GRACE_SECS)) => {} }

        let result = tokio::task::spawn_blocking(move || {
            let connected_keys: std::collections::HashSet<_> =
                manager.registered_session_keys().into_iter().collect();

            // Borrow and release the DB connection *before* acquiring any
            // per-session lifecycle stripe to preserve lock ordering.
            let active_ids: Vec<uuid::Uuid> = {
                use diesel::prelude::*;
                use schema::sessions;
                let mut conn = pool.get()?;
                sessions::table
                    .filter(sessions::status.eq(shared::SessionStatus::Active.as_str()))
                    .select(sessions::id)
                    .load(&mut conn)?
            };

            let candidate_ids: Vec<uuid::Uuid> = active_ids
                .into_iter()
                .filter(|id| !connected_keys.contains(id))
                .collect();

            if candidate_ids.is_empty() {
                tracing::info!("No stale sessions to clean up after reconnect grace period");
                return anyhow::Ok(Vec::new());
            }

            anyhow::Ok(sweep_stale_active_sessions(&pool, &manager, &candidate_ids))
        })
        .await;

        match result {
            Ok(Ok(disconnected)) => {
                if !disconnected.is_empty() {
                    tracing::info!(
                        "Marked {} stale sessions as disconnected ({}s grace period elapsed)",
                        disconnected.len(),
                        RECONNECT_GRACE_SECS
                    );
                    for (session_id, session_name) in disconnected {
                        notifications.emit(crate::push::NotificationEvent::SessionDisconnected {
                            session_id,
                            session_name,
                        });
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::error!("Failed to query active sessions for cleanup: {}", e);
            }
            Err(e) => {
                tracing::error!("Stale session cleanup task panicked: {}", e);
            }
        }
    });
}

/// Periodically heal the `sessions.status` column against live truth (#1605).
///
/// `status` is written to `Disconnected` by five paths but back to `Active`
/// only on proxy registration, which is one-shot — so a single spurious
/// `Disconnected` write (a lost sweep race, a backend restart the proxy
/// outran) strands a live session as greyed-out forever, since nothing sets it
/// back. `SessionManager` holds the authoritative live set, so promote any row
/// it says is connected but the column calls `Disconnected` back to `Active`.
///
/// Promote-only by design: the demote direction (Active → Disconnected) is
/// already handled correctly by the generation-guarded socket teardown and the
/// startup sweep, and running it on a tick would both race those paths and
/// re-fire `SessionDisconnected` pushes. Each candidate is re-checked under
/// [`crate::db::session_lifecycle::lock_proxy_lifecycle`], so this cannot
/// disturb `Replaced`, `paused`, or a concurrently disconnecting session.
pub async fn reconcile_session_status(app_state: Arc<AppState>) {
    let live: Vec<uuid::Uuid> = app_state.session_manager.registered_session_keys();
    if live.is_empty() {
        return;
    }

    let pool = app_state.db_pool.clone();
    let manager = app_state.session_manager.clone();
    let result =
        tokio::task::spawn_blocking(move || reconcile_live_candidates(&pool, &manager, &live))
            .await;

    match result {
        Ok(n) if n > 0 => {
            tracing::info!("Reconciled {n} live session(s) from disconnected back to active");
        }
        Ok(_) => {}
        Err(e) => tracing::error!("session status reconcile task panicked: {e}"),
    }
}

/// Evict proxy/launcher connections that have gone silent past their
/// liveness deadline (see `session_manager/liveness.rs`, #1256). The
/// eviction cancels each stale connection's socket task, so the client's
/// reconnect logic recovers automatically.
pub async fn run_liveness_sweep(app_state: Arc<AppState>) {
    if let Err(e) = crate::handlers::session_spawn::sweep(app_state.clone()).await {
        tracing::error!("{}: {:?}", crate::markers::SPAWN_LIFECYCLE_FAILED, e);
    }
    use crate::handlers::websocket::{
        LAUNCHER_LIVENESS_DEADLINE_SECS, PROXY_LIVENESS_DEADLINE_SECS,
    };

    let expired = app_state.session_manager.sweep_expired_pending_messages();
    if expired > 0 {
        tracing::info!("Expired {expired} queued messages for disconnected proxies");
    }
    let (proxies, launchers) = app_state.session_manager.sweep_stale_connections(
        PROXY_LIVENESS_DEADLINE_SECS,
        LAUNCHER_LIVENESS_DEADLINE_SECS,
    );
    if proxies > 0 || launchers > 0 {
        tracing::warn!(
            "Liveness sweep evicted {} proxy and {} launcher connection(s)",
            proxies,
            launchers
        );
    }
    app_state
        .session_manager
        .sweep_stale_agent_progress(crate::handlers::websocket::PROGRESS_BAR_TTL);
}
