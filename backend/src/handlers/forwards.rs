//! Port-forward registration (docs/PORT_FORWARDING.md): a session has at most
//! one forwarded port. `session_forwards` holds it; `forward_subdomains` is the
//! current auto label ↔ session lookup the reverse proxy routes by. An agent that
//! needs several services fronts them behind its own reverse proxy on the one
//! forwarded port.
//!
//! Mounted at both `/api/sessions/{id}/forwards` (browser) and
//! `/api/agent/sessions/{id}/forwards` (CLI) — [`resolve_user`] accepts a
//! session cookie or a `Bearer` proxy token, so the handlers are shared.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{OriginalUri, Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use tower_cookies::Cookies;
use tracing::info;
use uuid::Uuid;

use shared::api::{
    CreateForwardRequest, CreateForwardResponse, ForwardFailure, ForwardInfo,
    SessionForwardsResponse,
};
use shared::{ForwardPortFields, ServerToClient, ServerToProxy};

use crate::errors::AppError;
use crate::handlers::agent_comms::resolve_user;
use crate::models::{NewForwardSubdomain, NewSessionForward, Session, SessionForward};
use crate::AppState;

/// How long to wait for the proxy's `ForwardStatus` probe reply before
/// reporting "unknown" (`listening: None`) — covers proxies that predate
/// forwarding support and never answer.
const FORWARD_STATUS_TIMEOUT: Duration = Duration::from_secs(3);

/// Length of a subdomain label in hex chars (32 bits). Short by design; the
/// LUT + collision-retry in [`rotate_subdomain_label`] keeps it unambiguous.
const LABEL_HEX_LEN: usize = 8;

/// Public URL for a forward: `{scheme}://{label}.{domain}/`. Errors when
/// `PORTAL_FORWARD_DOMAIN` is unset (forwarding disabled).
fn forward_url(app_state: &AppState, label: &str) -> Result<String, AppError> {
    let domain = app_state
        .forward_domain
        .as_deref()
        .ok_or(AppError::ServiceUnavailable(
            "Forwarding is not configured on this server",
        ))?;
    let scheme = if app_state.public_url.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    Ok(format!("{scheme}://{label}.{domain}/"))
}

fn to_forward_info(
    app_state: &AppState,
    row: &SessionForward,
    label: &str,
) -> Result<ForwardInfo, AppError> {
    // Latest probe verdict from the proxy's background health check; `None`
    // until a probe has reported (drives the chip tint + app-name tooltip).
    let health = app_state
        .session_manager
        .forward_health(row.session_id, row.port as u16);
    Ok(ForwardInfo {
        port: row.port as u16,
        url: forward_url(app_state, label)?,
        created_at: DateTime::<Utc>::from_naive_utc_and_offset(row.created_at, Utc).to_rfc3339(),
        public: row.public,
        listening: health.as_ref().map(|h| h.listening),
        process: health.and_then(|h| h.process),
    })
}

fn label_candidate() -> String {
    hex::encode(Uuid::new_v4().as_bytes())[..LABEL_HEX_LEN].to_string()
}

/// Mint a *fresh* auto subdomain label for this session's forward, replacing
/// any existing one. Called for a new forward or when its port **changes**
/// (a different local service), so a stale service worker, cookie, or browser
/// cache from the previous app cannot poison the new URL. Same-port
/// re-registration instead reuses the existing label via
/// [`ensure_subdomain_label`] (idempotent — see `create_forward`). Admin
/// custom-subdomain aliases are stored separately and continue to route.
fn rotate_subdomain_label(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
) -> Result<String, AppError> {
    use crate::schema::forward_subdomains as fs;
    use diesel::result::{DatabaseErrorKind, Error as DieselError};

    for _ in 0..256 {
        let candidate = label_candidate();
        let result = diesel::insert_into(fs::table)
            .values(&NewForwardSubdomain {
                label: candidate.clone(),
                session_id,
            })
            .on_conflict(fs::session_id)
            .do_update()
            .set((
                fs::label.eq(candidate.clone()),
                fs::created_at.eq(diesel::dsl::now),
            ))
            .execute(conn);

        match result {
            Ok(_) => return Ok(candidate),
            // The random auto label collided with another session's label PK.
            // Retry with a fresh candidate; all other DB errors are real.
            Err(DieselError::DatabaseError(DatabaseErrorKind::UniqueViolation, _)) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(AppError::Internal(
        "could not allocate a forward subdomain".to_string(),
    ))
}

/// Return the session's current auto subdomain label, allocating one only when
/// needed by legacy rows that predate the rotate-on-register behavior.
pub(crate) fn ensure_subdomain_label(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
) -> Result<String, AppError> {
    existing_label(conn, session_id)?.map_or_else(|| rotate_subdomain_label(conn, session_id), Ok)
}

/// Map a subdomain label back to its session (the reverse-proxy Host route).
/// A label resolves via the admin custom-subdomain table first, then the auto
/// `forward_subdomains` LUT — both route to the same session. The two
/// namespaces can't collide (auto labels are always 8-hex; custom labels are
/// rejected if 8-hex), so order only matters for the lookup, not correctness.
pub(crate) fn session_for_label(
    conn: &mut crate::db::DbConnection,
    label: &str,
) -> Result<Uuid, AppError> {
    use crate::schema::{custom_subdomains as cs, forward_subdomains as fs};
    if let Some(session_id) = cs::table
        .filter(cs::label.eq(label))
        .select(cs::session_id)
        .first::<Uuid>(conn)
        .optional()?
    {
        return Ok(session_id);
    }
    fs::table
        .filter(fs::label.eq(label))
        .select(fs::session_id)
        .first::<Uuid>(conn)
        .optional()?
        .ok_or(AppError::NotFound("forward"))
}

/// The session's current auto subdomain label, if one has been allocated.
fn existing_label(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
) -> Result<Option<String>, AppError> {
    use crate::schema::forward_subdomains as fs;
    Ok(fs::table
        .filter(fs::session_id.eq(session_id))
        .select(fs::label)
        .first::<String>(conn)
        .optional()?)
}

/// The session's forwarded port, if a forward is active.
pub(crate) fn active_forward_port(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
) -> Result<Option<u16>, AppError> {
    use crate::schema::session_forwards as sf;
    Ok(sf::table
        .filter(sf::session_id.eq(session_id))
        .select(sf::port)
        .first::<i32>(conn)
        .optional()?
        .map(|p| p as u16))
}

/// The session's forwarded `(port, public)`, if a forward is active. The
/// reverse proxy needs both: `public` decides whether to require auth.
pub(crate) fn active_forward(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
) -> Result<Option<(u16, bool)>, AppError> {
    use crate::schema::session_forwards as sf;
    Ok(sf::table
        .filter(sf::session_id.eq(session_id))
        .select((sf::port, sf::public))
        .first::<(i32, bool)>(conn)
        .optional()?
        .map(|(port, public)| (port as u16, public)))
}

/// Authorize `user_id` as a member of `session_id` and return the session.
/// Read access — sufficient to *see* and *use* the forward, never to change it.
pub(crate) fn member_session(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
    user_id: Uuid,
) -> Result<Session, AppError> {
    use crate::schema::{session_members, sessions};
    sessions::table
        .inner_join(session_members::table.on(session_members::session_id.eq(sessions::id)))
        .filter(sessions::id.eq(session_id))
        .filter(session_members::user_id.eq(user_id))
        .select(Session::as_select())
        .first(conn)
        // Only a missing row is "not found": a database error must not read
        // as the session (and its forward) being gone, which makes a managed
        // plugin service tear itself down (#2264).
        .optional()?
        .ok_or(AppError::NotFound("session"))
}

/// Authorize the *owner* of `session_id` (registering/moving/revoking a forward
/// exposes or tears down a loopback port on the proxy host — a strictly tighter
/// gate than transcript read access; the CLI clears it because the launcher's
/// bearer token resolves to the owner) **and** take a `FOR UPDATE` row lock on
/// the session, so concurrent forward mutations for the same session serialize
/// (the DB row is the per-session lock). Must run inside a transaction.
fn lock_owned_session(
    conn: &mut crate::db::DbConnection,
    session_id: Uuid,
    user_id: Uuid,
) -> Result<Session, AppError> {
    use crate::schema::sessions;
    sessions::table
        .filter(sessions::id.eq(session_id))
        .filter(sessions::user_id.eq(user_id))
        .select(Session::as_select())
        .for_update()
        .first(conn)
        .optional()?
        .ok_or(AppError::NotFound("session"))
}

/// POST …/sessions/{id}/forwards — set the session's single forwarded port
/// (replacing any current one), sync the proxy's allowlist, and report the
/// probe-dial result plus any port that was replaced.
pub async fn create_forward(
    State(app_state): State<Arc<AppState>>,
    Path(session_id): Path<Uuid>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    cookies: Cookies,
    Json(req): Json<CreateForwardRequest>,
) -> Result<Json<CreateForwardResponse>, AppError> {
    if req.port == 0 {
        return Err(AppError::BadRequest("port must be 1-65535"));
    }
    let user_id = resolve_user(&app_state, &headers, &cookies)?;
    let mut conn = app_state.conn()?;
    if app_state.forward_domain.is_none() {
        return Err(AppError::ServiceUnavailable(
            "Forwarding is not configured on this server",
        ));
    }

    // All DB work in one transaction under a per-session row lock, so a
    // concurrent `forward`/`forward`/`close` for the same session serializes —
    // otherwise two racing calls could each read `previous_port` before the
    // other commits and skip the `ForwardClose(old)` that keeps the proxy
    // allowlist in step with the DB. Commit before any proxy I/O so the 3s
    // probe wait never holds the lock.
    let (session, row, label, replaced_port) = conn.transaction::<_, AppError, _>(|conn| {
        use crate::schema::session_forwards;
        let session = lock_owned_session(conn, session_id, user_id)?;
        let previous_port = active_forward_port(conn, session_id)?;
        let replaced_port = previous_port.filter(|p| *p != req.port);

        // At most one row per session: insert, or move the existing port.
        diesel::insert_into(session_forwards::table)
            .values(&NewSessionForward {
                session_id,
                port: req.port as i32,
            })
            .on_conflict(session_forwards::session_id)
            .do_update()
            .set(session_forwards::port.eq(req.port as i32))
            .execute(conn)?;
        // A port change points the forward at a *different* local service, so
        // any prior public opt-in must not transfer to it — reset to private.
        // (The agent can move the port with the owner-resolved token; public
        // exposure requires a fresh, explicit owner toggle.) Idempotent
        // same-port re-registration keeps the flag.
        if replaced_port.is_some() {
            diesel::update(
                session_forwards::table.filter(session_forwards::session_id.eq(session_id)),
            )
            .set(session_forwards::public.eq(false))
            .execute(conn)?;
        }
        let row: SessionForward = session_forwards::table
            .filter(session_forwards::session_id.eq(session_id))
            .select(SessionForward::as_select())
            .first(conn)?;
        // Closing removes the active forward, not its historical label. A new
        // forward therefore needs a fresh origin even when that label exists.
        // Only an active same-port re-registration is idempotent (#1476).
        let label = if needs_fresh_origin(previous_port, req.port) {
            rotate_subdomain_label(conn, session_id)?
        } else {
            ensure_subdomain_label(conn, session_id)?
        };
        if replaced_port.is_some() {
            crate::audit::session_access(
                conn,
                user_id,
                session_id,
                crate::audit::SessionAccess::ForwardClosed,
            )?;
        }
        if previous_port != Some(req.port) {
            crate::audit::session_access(
                conn,
                user_id,
                session_id,
                crate::audit::SessionAccess::ForwardOpened,
            )?;
        }
        Ok((session, row, label, replaced_port))
    })?;

    drop(conn);

    // Drop the replaced port from the proxy's allowlist (and its live
    // streams), plus its cached health verdict.
    if let Some(old) = replaced_port {
        app_state
            .session_manager
            .forget_forward_health(session_id, old);
        app_state.session_manager.send_to_connected_session(
            &session.session_key,
            ServerToProxy::ForwardClose(ForwardPortFields { port: old }),
        );
    }

    // Sync the proxy's allowlist for the new port and wait (briefly) for its
    // probe verdict.
    let status_rx = app_state
        .session_manager
        .register_forward_status(session_id, req.port);
    let sent = app_state.session_manager.send_to_connected_session(
        &session.session_key,
        ServerToProxy::ForwardOpen(ForwardPortFields { port: req.port }),
    );
    let (listening, probe_error) = if sent {
        match tokio::time::timeout(FORWARD_STATUS_TIMEOUT, status_rx).await {
            Ok(Ok(status)) => (Some(status.listening), status.error),
            _ => {
                app_state
                    .session_manager
                    .cancel_forward_status(session_id, req.port);
                (None, None)
            }
        }
    } else {
        app_state
            .session_manager
            .cancel_forward_status(session_id, req.port);
        (None, None)
    };

    // Only an agent/CLI launch asks the portal to present the app. The browser
    // mutation route remains a quiet data change, so future management UI can
    // register a forward without unexpectedly replacing the user's surface.
    let open_preview = uri.path().starts_with("/api/agent/");
    app_state.session_manager.broadcast_to_web_clients(
        &session.session_key,
        ServerToClient::ForwardsChanged {
            session_id,
            open_preview,
        },
    );
    info!(
        "Forward set: session {} port {} (replaced: {:?}, listening: {:?})",
        session_id, req.port, replaced_port, listening
    );

    Ok(Json(CreateForwardResponse {
        forward: to_forward_info(&app_state, &row, &label)?,
        replaced_port,
        listening,
        probe_error,
    }))
}

/// GET …/sessions/{id}/forwards — the session's forward (0 or 1). Empty (not an
/// error) when forwarding is disabled, so session views don't 503 on load.
pub async fn list_forwards(
    State(app_state): State<Arc<AppState>>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<Json<SessionForwardsResponse>, AppError> {
    let user_id = resolve_user(&app_state, &headers, &cookies)?;
    let mut conn = app_state.conn()?;
    let session = member_session(&mut conn, session_id, user_id)?;

    if app_state.forward_domain.is_none() {
        return Ok(Json(SessionForwardsResponse {
            forwards: vec![],
            recent_failures: vec![],
            connections: vec![],
            connection_limit: shared::api::FORWARD_STREAM_LIMIT,
        }));
    }

    use crate::schema::session_forwards;
    let row = session_forwards::table
        .filter(session_forwards::session_id.eq(session_id))
        .select(SessionForward::as_select())
        .first::<SessionForward>(&mut conn)
        .optional()?;
    let forwards = match (row, existing_label(&mut conn, session_id)?) {
        (Some(row), Some(label)) => vec![to_forward_info(&app_state, &row, &label)?],
        _ => vec![],
    };
    Ok(Json(SessionForwardsResponse {
        forwards,
        recent_failures: recent_failures(&app_state, session_id),
        connections: app_state
            .session_manager
            .forward_connections(&session.session_key, None),
        connection_limit: shared::api::FORWARD_STREAM_LIMIT,
    }))
}

/// The session's recent forward failures as wire [`ForwardFailure`]s (newest
/// first), for the agent-visible readout (#1476).
fn recent_failures(app_state: &AppState, session_id: Uuid) -> Vec<ForwardFailure> {
    app_state
        .session_manager
        .recent_forward_failures(session_id)
        .into_iter()
        .filter_map(|(epoch, err, port)| {
            DateTime::<Utc>::from_timestamp(epoch, 0).map(|at| ForwardFailure {
                code: err.code().to_string(),
                port,
                at: at.to_rfc3339(),
            })
        })
        .collect()
}

/// DELETE …/sessions/{id}/forwards — revoke the session's forward (owner only).
/// Drops the row and tells the proxy to close the port and its live streams.
/// The next registration rotates to a fresh auto subdomain.
pub async fn delete_forward(
    State(app_state): State<Arc<AppState>>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<StatusCode, AppError> {
    let user_id = resolve_user(&app_state, &headers, &cookies)?;
    let mut conn = app_state.conn()?;

    // Same per-session serialization as create_forward: lock the session row,
    // read + delete the forward atomically, commit, then do proxy I/O.
    let (session, port) = conn.transaction::<_, AppError, _>(|conn| {
        use crate::schema::session_forwards;
        let session = lock_owned_session(conn, session_id, user_id)?;
        let Some(port) = active_forward_port(conn, session_id)? else {
            return Err(AppError::NotFound("forward"));
        };
        diesel::delete(session_forwards::table.filter(session_forwards::session_id.eq(session_id)))
            .execute(conn)?;
        crate::audit::session_access(
            conn,
            user_id,
            session_id,
            crate::audit::SessionAccess::ForwardClosed,
        )?;
        Ok((session, port))
    })?;

    // Best effort — a disconnected proxy re-syncs from the DB on reconnect.
    app_state
        .session_manager
        .forget_forward_health(session_id, port);
    app_state.session_manager.send_to_connected_session(
        &session.session_key,
        ServerToProxy::ForwardClose(ForwardPortFields { port }),
    );
    app_state.session_manager.broadcast_to_web_clients(
        &session.session_key,
        ServerToClient::ForwardsChanged {
            session_id,
            open_preview: false,
        },
    );
    info!("Forward revoked: session {} port {}", session_id, port);

    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/forwards — the caller's active forwards across the sessions they
/// own, for the Settings ▸ Sessions tab. Owner-scoped, since only the owner
/// can toggle a forward public. Empty (not an error) when forwarding is
/// disabled.
pub async fn list_user_forwards(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    cookies: Cookies,
) -> Result<Json<shared::api::UserForwardsResponse>, AppError> {
    let user_id = resolve_user(&app_state, &headers, &cookies)?;
    let mut conn = app_state.conn()?;

    if app_state.forward_domain.is_none() {
        return Ok(Json(shared::api::UserForwardsResponse { forwards: vec![] }));
    }

    use crate::schema::{forward_subdomains, session_forwards, sessions};
    let rows: Vec<(SessionForward, String, String, String)> = session_forwards::table
        .inner_join(sessions::table.on(sessions::id.eq(session_forwards::session_id)))
        .inner_join(
            forward_subdomains::table
                .on(forward_subdomains::session_id.eq(session_forwards::session_id)),
        )
        .filter(sessions::user_id.eq(user_id))
        .select((
            SessionForward::as_select(),
            sessions::session_name,
            sessions::session_key,
            forward_subdomains::label,
        ))
        .order(session_forwards::created_at.desc())
        .load(&mut conn)?;

    let forwards = rows
        .into_iter()
        .map(|(row, session_name, session_key, label)| {
            Ok(shared::api::UserForwardInfo {
                session_id: row.session_id,
                session_name,
                port: row.port as u16,
                url: forward_url(&app_state, &label)?,
                public: row.public,
                connections: app_state
                    .session_manager
                    .forward_connections(&session_key, Some(row.port as u16)),
            })
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    Ok(Json(shared::api::UserForwardsResponse { forwards }))
}

/// PATCH /api/sessions/{id}/forwards/public — set the forward's public flag
/// (owner only). Public forwards serve without the token-handoff auth.
pub async fn set_forward_public(
    State(app_state): State<Arc<AppState>>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    cookies: Cookies,
    Json(req): Json<shared::api::SetForwardPublicRequest>,
) -> Result<StatusCode, AppError> {
    let user_id = resolve_user(&app_state, &headers, &cookies)?;
    let mut conn = app_state.conn()?;

    // Serialize with create/delete via the same per-session row lock.
    let session = conn.transaction::<_, AppError, _>(|conn| {
        use crate::schema::session_forwards;
        let session = lock_owned_session(conn, session_id, user_id)?;
        let updated = diesel::update(
            session_forwards::table.filter(session_forwards::session_id.eq(session_id)),
        )
        .set(session_forwards::public.eq(req.public))
        .execute(conn)?;
        if updated == 0 {
            return Err(AppError::NotFound("forward"));
        }
        let action = if req.public {
            crate::audit::SessionAccess::ForwardMadePublic
        } else {
            crate::audit::SessionAccess::ForwardMadePrivate
        };
        crate::audit::session_access(conn, user_id, session_id, action)?;
        Ok(session)
    })?;

    app_state.session_manager.broadcast_to_web_clients(
        &session.session_key,
        ServerToClient::ForwardsChanged {
            session_id,
            open_preview: false,
        },
    );
    info!(
        "Forward visibility: session {} public={}",
        session_id, req.public
    );

    Ok(StatusCode::NO_CONTENT)
}

/// A closed-and-reopened preview must not inherit a previous app's worker.
fn needs_fresh_origin(previous_port: Option<u16>, port: u16) -> bool {
    previous_port != Some(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopened_and_replaced_forwards_get_fresh_origins() {
        assert!(needs_fresh_origin(None, 3000));
        assert!(needs_fresh_origin(Some(3000), 3001));
        assert!(!needs_fresh_origin(Some(3000), 3000));
    }

    #[test]
    fn auto_label_candidates_are_short_lower_hex() {
        let label = label_candidate();
        assert_eq!(label.len(), LABEL_HEX_LEN);
        assert!(label
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
}
