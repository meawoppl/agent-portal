//! Admin dashboard API handlers
//!
//! These endpoints are restricted to users with is_admin=true.

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double};
use shared::api::{
    AdminSessionInfo, AdminSessionsResponse, AdminStats, AdminUserEntry, AdminUsersResponse,
    UpdateUserRequest,
};
use std::sync::Arc;
use tower_cookies::Cookies;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    db::get_all_user_usage, errors::AppError, handlers::responses::EmptyResponse, models::User,
    schema, AppState,
};

// ============================================================================
// Admin Guard - extracts and validates admin user from cookies
// ============================================================================

/// Extract the current user from bearer/cookies and verify they are an admin.
/// Returns the User if they are an admin, or an appropriate application error.
pub fn require_admin(
    app_state: &Arc<AppState>,
    headers: &HeaderMap,
    cookies: &Cookies,
) -> Result<User, AppError> {
    let user = crate::auth::extract_user(app_state, Some(headers), cookies)?;

    if !user.is_admin {
        warn!("Non-admin user {} attempted admin access", user.id);
        return Err(AppError::Forbidden);
    }

    Ok(user)
}

// ============================================================================
// Stats Endpoint - System overview statistics
// ============================================================================

/// Read-only operational counters and queue pressure, restricted to administrators.
pub(crate) async fn operational_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<Json<crate::operational_metrics::OperationalStats>, AppError> {
    require_admin(&state, &headers, &cookies)?;
    Ok(Json(crate::operational_metrics::operational_stats(&state)?))
}

/// Aggregated user counts from a single query.
#[derive(QueryableByName)]
struct UserStats {
    #[diesel(sql_type = BigInt)]
    total: i64,
    #[diesel(sql_type = BigInt)]
    admin_count: i64,
    #[diesel(sql_type = BigInt)]
    disabled_count: i64,
}

/// Aggregated session counts and cost/token sums from a single query.
#[derive(QueryableByName)]
struct SessionStats {
    #[diesel(sql_type = BigInt)]
    total: i64,
    #[diesel(sql_type = BigInt)]
    active_count: i64,
    #[diesel(sql_type = Double)]
    spend_usd: f64,
    #[diesel(sql_type = BigInt)]
    sum_input_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_output_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_cache_creation_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_cache_read_tokens: i64,
}

/// Aggregated deleted-session cost/token sums from a single query.
#[derive(QueryableByName)]
struct DeletedCostStats {
    #[diesel(sql_type = Double)]
    spend_usd: f64,
    #[diesel(sql_type = BigInt)]
    sum_input_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_output_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_cache_creation_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_cache_read_tokens: i64,
}

/// Thinking + sub-agent token sums, which live only on `turn_metrics` (they
/// are not tracked on the session row — see `AdminStats` field docs).
#[derive(QueryableByName)]
struct TurnTokenStats {
    #[diesel(sql_type = BigInt)]
    sum_thinking_tokens: i64,
    #[diesel(sql_type = BigInt)]
    sum_subagent_tokens: i64,
}

pub async fn get_stats(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<Json<AdminStats>, AppError> {
    let admin = require_admin(&app_state, &headers, &cookies)?;
    info!("Admin {} requested system stats", admin.id);

    let mut conn = app_state.conn()?;

    // Query 1: All user counts in one pass
    let user_stats: UserStats = diesel::sql_query(
        "SELECT COUNT(*) as total, \
         COUNT(*) FILTER (WHERE is_admin) as admin_count, \
         COUNT(*) FILTER (WHERE disabled) as disabled_count \
         FROM users",
    )
    .get_result(&mut conn)
    .map_err(|e| admin_db_query("Failed to query user stats", e))?;

    // Query 2: All session counts + cost/token sums in one pass
    let session_stats: SessionStats = diesel::sql_query(
        "SELECT COUNT(*) as total, \
         COUNT(*) FILTER (WHERE status = $1) as active_count, \
         COALESCE(SUM(total_cost_usd), 0.0)::float8 as spend_usd, \
         COALESCE(SUM(input_tokens), 0)::bigint as sum_input_tokens, \
         COALESCE(SUM(output_tokens), 0)::bigint as sum_output_tokens, \
         COALESCE(SUM(cache_creation_tokens), 0)::bigint as sum_cache_creation_tokens, \
         COALESCE(SUM(cache_read_tokens), 0)::bigint as sum_cache_read_tokens \
         FROM sessions",
    )
    .bind::<diesel::sql_types::Text, _>(shared::SessionStatus::Active.as_str())
    .get_result(&mut conn)
    .map_err(|e| admin_db_query("Failed to query session stats", e))?;

    // Query 3: Deleted session cost/token sums in one pass
    let deleted_stats: DeletedCostStats = diesel::sql_query(
        "SELECT \
         COALESCE(SUM(cost_usd), 0.0)::float8 as spend_usd, \
         COALESCE(SUM(input_tokens), 0)::bigint as sum_input_tokens, \
         COALESCE(SUM(output_tokens), 0)::bigint as sum_output_tokens, \
         COALESCE(SUM(cache_creation_tokens), 0)::bigint as sum_cache_creation_tokens, \
         COALESCE(SUM(cache_read_tokens), 0)::bigint as sum_cache_read_tokens \
         FROM deleted_session_costs",
    )
    .get_result(&mut conn)
    .map_err(|e| admin_db_query("Failed to query deleted session stats", e))?;

    // Query 4: thinking + sub-agent tokens — sourced from turn_metrics, the
    // only place they are recorded (they are not on the session row). Covers
    // retained turn-metrics rows only.
    let turn_token_stats: TurnTokenStats = diesel::sql_query(
        "SELECT \
         COALESCE(SUM(thinking_tokens), 0)::bigint as sum_thinking_tokens, \
         COALESCE(SUM(subagent_tokens), 0)::bigint as sum_subagent_tokens \
         FROM turn_metrics",
    )
    .get_result(&mut conn)
    .map_err(|e| admin_db_query("Failed to query turn-metrics token stats", e))?;

    // Get connected client counts from session manager (no DB query needed)
    let connected_proxy_clients = app_state.session_manager.connected_proxy_count();
    let connected_web_clients = app_state.session_manager.connected_web_client_count();

    Ok(Json(AdminStats {
        total_users: user_stats.total,
        admin_users: user_stats.admin_count,
        disabled_users: user_stats.disabled_count,
        total_sessions: session_stats.total,
        active_sessions: session_stats.active_count,
        connected_proxy_clients,
        connected_web_clients,
        total_spend_usd: session_stats.spend_usd + deleted_stats.spend_usd,
        total_input_tokens: session_stats.sum_input_tokens + deleted_stats.sum_input_tokens,
        total_output_tokens: session_stats.sum_output_tokens + deleted_stats.sum_output_tokens,
        total_cache_creation_tokens: session_stats.sum_cache_creation_tokens
            + deleted_stats.sum_cache_creation_tokens,
        total_cache_read_tokens: session_stats.sum_cache_read_tokens
            + deleted_stats.sum_cache_read_tokens,
        total_thinking_tokens: turn_token_stats.sum_thinking_tokens,
        total_subagent_tokens: turn_token_stats.sum_subagent_tokens,
    }))
}

// ============================================================================
// Users Endpoint - List and manage users
// ============================================================================

pub async fn list_users(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<Json<AdminUsersResponse>, AppError> {
    let admin = require_admin(&app_state, &headers, &cookies)?;
    info!("Admin {} requested user list", admin.id);

    let mut conn = app_state.conn()?;

    // Get all users
    let users: Vec<User> = schema::users::table
        .order(schema::users::created_at.desc())
        .load(&mut conn)
        .map_err(|e| admin_db_query("Failed to load users", e))?;

    // Get session counts and usage for all users in two grouped queries
    let usage_by_user = get_all_user_usage(&mut conn).unwrap_or_default();

    let user_infos = users
        .into_iter()
        .map(|user| {
            let usage = usage_by_user.get(&user.id).cloned().unwrap_or_default();

            AdminUserEntry {
                id: user.id,
                email: user.email,
                name: user.name,
                avatar_url: user.avatar_url,
                is_admin: user.is_admin,
                disabled: user.disabled,
                created_at: user.created_at.to_string(),
                session_count: usage.session_count,
                total_spend_usd: usage.cost_usd,
                total_input_tokens: usage.input_tokens,
                total_output_tokens: usage.output_tokens,
                total_cache_creation_tokens: usage.cache_creation_tokens,
                total_cache_read_tokens: usage.cache_read_tokens,
            }
        })
        .collect();

    Ok(Json(AdminUsersResponse { users: user_infos }))
}

pub async fn update_user(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
    Path(user_id): Path<Uuid>,
    Json(update): Json<UpdateUserRequest>,
) -> Result<EmptyResponse, AppError> {
    let admin = require_admin(&app_state, &headers, &cookies)?;

    // Prevent admin from demoting themselves
    if user_id == admin.id && update.is_admin == Some(false) {
        warn!(
            "Admin {} attempted to remove their own admin status",
            admin.id
        );
        return Err(AppError::BadRequest(
            "admin cannot remove their own admin status",
        ));
    }

    // Prevent admin from disabling themselves
    if user_id == admin.id && update.disabled == Some(true) {
        warn!("Admin {} attempted to disable their own account", admin.id);
        return Err(AppError::BadRequest(
            "admin cannot disable their own account",
        ));
    }

    let mut conn = app_state.conn()?;

    schema::users::table
        .find(user_id)
        .select(schema::users::id)
        .first::<Uuid>(&mut conn)
        .optional()?
        .ok_or(AppError::NotFound("user"))?;

    let changed =
        update.is_admin.is_some() || update.disabled.is_some() || update.ban_reason.is_some();

    // Build update query
    if let Some(is_admin_val) = update.is_admin {
        diesel::update(schema::users::table.find(user_id))
            .set(schema::users::is_admin.eq(is_admin_val))
            .execute(&mut conn)
            .map_err(|e| admin_db_query("Failed to update user admin status", e))?;
        info!(
            "Admin {} set is_admin={} for user {}",
            admin.id, is_admin_val, user_id
        );
    }

    if let Some(disabled_val) = update.disabled {
        diesel::update(schema::users::table.find(user_id))
            .set(schema::users::disabled.eq(disabled_val))
            .execute(&mut conn)
            .map_err(|e| admin_db_query("Failed to update user disabled status", e))?;
        info!(
            "Admin {} set disabled={} for user {}",
            admin.id, disabled_val, user_id
        );

        // If banning, revoke all tokens and delete all sessions/data
        if disabled_val {
            use crate::schema::proxy_auth_tokens;

            // Revoke all proxy tokens
            let revoked_count = diesel::update(
                proxy_auth_tokens::table.filter(proxy_auth_tokens::user_id.eq(user_id)),
            )
            .set(proxy_auth_tokens::revoked.eq(true))
            .execute(&mut conn)
            .map_err(|e| admin_db_query("Failed to revoke user tokens", e))?;
            if revoked_count > 0 {
                info!(
                    "Revoked {} proxy tokens for banned user {}",
                    revoked_count, user_id
                );
            }

            // Delete all user's sessions and associated data
            let (deleted_sessions, deleted_messages, deleted_members) =
                super::helpers::delete_user_sessions(
                    &mut conn,
                    user_id,
                    &app_state.session_manager,
                )
                .map_err(|e| {
                    AppError::Internal(format!("Failed to delete user sessions: {e:?}"))
                })?;

            if deleted_sessions > 0 {
                info!(
                    "Deleted {} sessions, {} messages, {} members for banned user {}",
                    deleted_sessions, deleted_messages, deleted_members, user_id
                );
            }
        }
    }

    // Handle ban_reason update
    if let Some(reason) = update.ban_reason {
        diesel::update(schema::users::table.find(user_id))
            .set(schema::users::ban_reason.eq(reason.as_ref()))
            .execute(&mut conn)
            .map_err(|e| admin_db_query("Failed to update ban reason", e))?;
        info!("Admin {} set ban_reason for user {}", admin.id, user_id);
    }

    if changed {
        crate::audit::record(
            &mut conn,
            Some(admin.id),
            Some(user_id),
            crate::audit::Action::AdminUserChanged,
            "success",
            None,
        )?;
    }

    Ok(EmptyResponse::NO_CONTENT)
}

// ============================================================================
// Sessions Endpoint - List and manage all sessions
// ============================================================================

pub async fn list_sessions(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<Json<AdminSessionsResponse>, AppError> {
    let admin = require_admin(&app_state, &headers, &cookies)?;
    info!("Admin {} requested sessions list", admin.id);

    let mut conn = app_state.conn()?;

    // Get all sessions with user email
    let results: Vec<(crate::models::Session, String)> = schema::sessions::table
        .inner_join(schema::users::table)
        .select((schema::sessions::all_columns, schema::users::email))
        .order(schema::sessions::last_activity.desc())
        .load(&mut conn)
        .map_err(|e| admin_db_query("Failed to load sessions", e))?;

    let session_infos: Vec<AdminSessionInfo> = results
        .into_iter()
        .map(|(session, user_email)| {
            let is_connected = app_state
                .session_manager
                .is_proxy_connected(session.id.to_string().as_str());

            AdminSessionInfo {
                id: session.id,
                user_id: session.user_id,
                user_email,
                session_name: session.session_name,
                working_directory: session.working_directory,
                git_branch: session.git_branch,
                status: session.status,
                total_cost_usd: session.total_cost_usd,
                created_at: session.created_at.to_string(),
                last_activity: session.last_activity.to_string(),
                is_connected,
                hostname: session.hostname,
            }
        })
        .collect();

    Ok(Json(AdminSessionsResponse {
        sessions: session_infos,
    }))
}

pub async fn delete_session(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
    Path(session_id): Path<Uuid>,
) -> Result<EmptyResponse, AppError> {
    let admin = require_admin(&app_state, &headers, &cookies)?;

    let mut conn = app_state.conn()?;

    // Get session info for logging and cost tracking
    let session: crate::models::Session = schema::sessions::table
        .find(session_id)
        .first(&mut conn)
        .map_err(|_| AppError::NotFound("session"))?;

    // Same close path as the owner-facing `DELETE /api/sessions/{id}`: archive
    // first, tell the proxy and the launcher to stop, then delete the rows.
    // Keeping both routes on one implementation preserves configured history
    // and ensures the launcher cannot retain a process for a deleted session.
    super::sessions::close_session(&app_state, conn, &session).await?;

    crate::audit::observe(
        &app_state,
        Some(admin.id),
        Some(session_id),
        crate::audit::Action::AdminSessionClosed,
        "success",
        None,
    );

    info!(
        "Admin {} closed session {} ({}) - cost ${:.4} recorded",
        admin.id, session_id, session.session_name, session.total_cost_usd
    );

    Ok(EmptyResponse::NO_CONTENT)
}

fn admin_db_query(context: &str, error: diesel::result::Error) -> AppError {
    AppError::DbQuery(format!("{context}: {error}"))
}

#[cfg(test)]
mod operational_stats_tests {
    use super::*;
    use crate::test_support::{insert_user, shared_pool, test_app_state};

    #[tokio::test]
    async fn only_an_admin_can_read_process_counters() {
        let Some(pool) = shared_pool() else { return };
        let state = Arc::new(test_app_state(pool));
        let mut conn = state.conn().unwrap();
        let user = insert_user(&mut conn, "operations");
        let cookies = Cookies::default();
        cookies
            .signed(&state.cookie_key)
            .add(tower_cookies::Cookie::new(
                shared::protocol::SESSION_COOKIE_NAME,
                user.id.to_string(),
            ));
        let read = || operational_stats(State(state.clone()), HeaderMap::new(), cookies.clone());
        assert!(matches!(read().await, Err(AppError::Forbidden)));
        diesel::update(schema::users::table.find(user.id))
            .set(schema::users::is_admin.eq(true))
            .execute(&mut conn)
            .unwrap();
        let Json(stats) = read().await.unwrap();
        let fields = serde_json::to_value(stats).unwrap();
        assert!(fields["pending_input_rows"].is_number());
        assert!(fields["proxy_resumes_total"].is_number());
        assert!(fields["archive_pass_failures_total"].is_number());
        assert!(fields["retention_requeued_sessions_total"].is_number());
    }
}
