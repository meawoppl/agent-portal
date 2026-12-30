//! Retention cleanup tasks: message retention, session age expiry, device flow
//! code purging, and expired/revoked/leaked token cleanup.

use std::sync::Arc;

use crate::handlers;
use crate::markers::RETENTION_TRIM_HELD;
use crate::models;
use crate::schema;
use crate::AppState;

use super::archive::{archive_retention_candidates, ensure_session_archived};

/// Purge expired device flow codes from the in-memory store
pub async fn purge_expired_device_codes(app_state: Arc<AppState>) {
    let Some(store) = &app_state.device_flow_store else {
        return;
    };
    let mut map = store.write().await;
    let before = map.len();
    map.retain(|_, state| state.expires_at > std::time::SystemTime::now());
    let removed = before - map.len();
    if removed > 0 {
        tracing::debug!("Purged {} expired device flow codes", removed);
    }
}

/// Run retention cleanup: delete old messages and truncate per-session counts
pub async fn run_retention_cleanup(app_state: Arc<AppState>) {
    crate::operational_metrics::retention_ran();
    use handlers::retention::RetentionConfig;

    let cleanup_manager = app_state.session_manager.clone();
    let age_cursor = cleanup_manager.retention_age_cursor();
    let db_pool = app_state.db_pool.clone();
    let archive = app_state.archive.clone();
    let config = RetentionConfig::new(
        app_state.message_retention_count,
        app_state.message_retention_days,
    );

    // Everything below is blocking work — synchronous Diesel queries plus, with
    // an object-store archive, `block_on` reads inside
    // archive_retention_candidates. It MUST run on the blocking pool: those
    // reads panic ("Cannot start a runtime from within a runtime") when driven
    // from an async runtime worker, which silently killed this loop before
    // #1487 (the sweep at run_archive_sweep already uses spawn_blocking).
    let result = tokio::task::spawn_blocking(move || {
        use handlers::retention::{
            count_candidates, finish_count_candidates, with_cleanup_timeout,
        };

        let mut conn = db_pool.get()?;
        let dirty = with_cleanup_timeout(&mut conn, |conn| count_candidates(conn, config))?;
        let session_ids = dirty
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>();

        // #1258 phase 2: capture messages into the archive BEFORE the trim
        // deletes them from the hot DB. Archive-first is the invariant — a
        // session whose pre-trim archive FAILS this cycle has its trim HELD
        // (excluded from both delete paths below) and retried next cycle, so an
        // archive outage that coincides with a retention cycle never loses the
        // unarchived delta. Trade-off: the hot DB keeps growing for those
        // sessions until the archive recovers, which is the correct failure
        // mode (data preserved over a bounded space cost). This mirrors the
        // held semantics of run_session_age_cleanup. When archiving is DISABLED
        // the held set is empty and trims run exactly as before — running
        // retention without an archive is the operator's explicit choice.
        let (held_ids, count_candidates, age_candidates) = match &archive {
            Some(runtime) => {
                let plan = archive_retention_candidates(
                    &mut conn,
                    runtime,
                    &config,
                    &session_ids,
                    age_cursor,
                )?;
                cleanup_manager.set_retention_age_cursor(plan.next_age_cursor);
                (plan.held, plan.count_candidates, Some(plan.age_candidates))
            }
            None => (std::collections::HashSet::new(), session_ids, None),
        };
        if !held_ids.is_empty() {
            // Stable marker aligned with SESSION_ARCHIVE_FAILED: alert on this
            // to catch an archive outage that is silently blocking retention.
            tracing::warn!(
                "{RETENTION_TRIM_HELD} {} sessions pending archive",
                held_ids.len()
            );
        }

        let (age_deleted, count_deleted, retry) = handlers::retention::run_retention_cleanup(
            &mut conn,
            count_candidates,
            config,
            &held_ids,
            age_candidates.as_deref(),
        );
        with_cleanup_timeout(&mut conn, |conn| {
            finish_count_candidates(conn, dirty, &retry)
        })?;
        Ok::<_, anyhow::Error>((age_deleted, count_deleted, retry.len()))
    })
    .await;

    match result {
        Ok(Ok((age_deleted, count_deleted, retries))) => {
            crate::operational_metrics::retention_result(Some((
                age_deleted + count_deleted,
                retries,
            )));
            if age_deleted > 0 || count_deleted > 0 {
                tracing::info!(
                    "Retention cleanup complete: {} old, {} over-limit",
                    age_deleted,
                    count_deleted
                );
            }
        }
        Ok(Err(e)) => {
            crate::operational_metrics::retention_result(None);
            tracing::error!("Retention cleanup failed: {e}");
        }
        Err(e) => {
            crate::operational_metrics::retention_result(None);
            tracing::error!("Retention cleanup task panicked: {e}");
        }
    }
}

/// Delete sessions whose last_activity is older than SESSION_MAX_AGE_DAYS
pub async fn run_session_age_cleanup(app_state: Arc<AppState>) {
    let max_days = app_state.session_max_age_days;
    if max_days == 0 {
        return;
    }
    let db_pool = app_state.db_pool.clone();
    let archive = app_state.archive.clone();
    let manager = app_state.session_manager.clone();

    // Blocking work on the blocking pool: Diesel queries plus, with an
    // object-store archive, the same `block_on` reads inside
    // ensure_session_archived that would panic on an async runtime worker
    // (#1487, the twin of the retention path above).
    let result = tokio::task::spawn_blocking(move || {
        use diesel::prelude::*;
        use handlers::helpers::delete_session_rows;

        let mut conn = db_pool.get()?;

        let cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::days(i64::from(max_days));
        let old_sessions: Vec<models::Session> =
            handlers::retention::with_cleanup_timeout(&mut conn, |conn| {
                schema::sessions::table
                    .filter(schema::sessions::last_activity.lt(cutoff))
                    .load::<models::Session>(conn)
            })?;

        let mut deleted = 0;
        let mut held = 0;
        for session in &old_sessions {
            // #1258 phase 2: when archiving is enabled, an eligible session is
            // only deleted once it has a fresh archive; on archive failure the
            // deletion is HELD (retried next cycle) and the failure recorded —
            // retention can never silently destroy the last copy.
            if let Some(runtime) = &archive {
                if !ensure_session_archived(&mut conn, runtime, session) {
                    held += 1;
                    continue;
                }
            }
            match handlers::retention::with_cleanup_timeout(&mut conn, |conn| {
                delete_session_rows(conn, session, true)
            }) {
                Ok(_) => {
                    manager.forget_deleted_session(session.id);
                    deleted += 1;
                }
                Err(e) => tracing::error!("Failed to delete old session {}: {:?}", session.id, e),
            }
        }
        Ok::<(usize, usize), anyhow::Error>((deleted, held))
    })
    .await;

    match result {
        Ok(Ok((deleted, held))) => {
            if deleted > 0 || held > 0 {
                tracing::info!(
                    "Session age cleanup: deleted {} sessions older than {} days{}",
                    deleted,
                    max_days,
                    if held > 0 {
                        format!(" ({held} held pending archive)")
                    } else {
                        String::new()
                    }
                );
            }
        }
        Ok(Err(e)) => tracing::error!("Session age cleanup query failed: {e}"),
        Err(e) => tracing::error!("Session age cleanup task panicked: {e}"),
    }
}

/// Delete proxy auth tokens whose expiration is more than 7 days in the past.
pub async fn run_expired_token_cleanup(app_state: Arc<AppState>) {
    let db_pool = app_state.db_pool.clone();
    match tokio::task::spawn_blocking(move || {
        let mut conn = db_pool.get()?;
        handlers::retention::with_cleanup_timeout(&mut conn, delete_expired_tokens)?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::error!("Token cleanup failed: {error}"),
        Err(error) => tracing::error!("Token cleanup task panicked: {error}"),
    }
}

fn delete_expired_tokens(conn: &mut diesel::PgConnection) -> diesel::QueryResult<()> {
    use diesel::prelude::*;

    let token_cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::days(7);
    let expired = diesel::delete(
        schema::proxy_auth_tokens::table
            .filter(schema::proxy_auth_tokens::expires_at.lt(token_cutoff)),
    )
    .execute(conn)?;

    // Delete revoked credentials past the same window. Neither pass around this
    // one collects them: launcher-spawned tokens carry no expiry, and
    // `expires_at < cutoff` is never true for NULL, so every session that ever
    // ran left a revoked row behind forever — June credentials were still
    // listed in late August. A revoked token cannot authenticate, so it is kept
    // only long enough to stay visible in the UI after the fact.
    //
    // Aged on `created_at` because there is no `revoked_at` column. A token
    // revoked long after it was minted is therefore collected sooner than seven
    // days, which is harmless for a credential that can no longer be used — and
    // `created_at` is NOT NULL, so this cannot repeat the NULL-comparison bug it
    // exists to fix.
    let revoked = diesel::delete(
        schema::proxy_auth_tokens::table
            .filter(schema::proxy_auth_tokens::revoked.eq(true))
            .filter(schema::proxy_auth_tokens::created_at.lt(token_cutoff)),
    )
    .execute(conn)?;

    // Delete leaked launcher-spawned tokens (#1045). These are minted per
    // launch and only ever bound to a session on a *successful* proxy
    // registration; a launch whose proxy never registers leaves a
    // never-expiring, never-bound, never-revoked token behind. A legitimate
    // launch token is bound within seconds, so any still unbound an hour after
    // creation belongs to a failed launch and is safe to delete.
    let leak_cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::hours(1);
    let leaked = diesel::delete(
        schema::proxy_auth_tokens::table
            .filter(
                schema::proxy_auth_tokens::name
                    .eq(crate::handlers::proxy_tokens::LAUNCH_TOKEN_NAME),
            )
            .filter(schema::proxy_auth_tokens::session_id.is_null())
            .filter(schema::proxy_auth_tokens::created_at.lt(leak_cutoff)),
    )
    .execute(conn)?;
    if expired + revoked + leaked > 0 {
        tracing::info!("Token cleanup: {expired} expired, {revoked} revoked, {leaked} leaked");
    }
    Ok(())
}
