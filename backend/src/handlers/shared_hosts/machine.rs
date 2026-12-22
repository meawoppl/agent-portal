use super::{hosts, locked_host, require_access, running_users, Host};
use crate::{auth::BrowserUserId, errors::AppError, AppState};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use chrono::{Duration, Utc};
use diesel::prelude::*;
use rand::RngCore;
use shared::api::shared_hosts::{
    AcknowledgeHostRestart, EnrollSharedHost, EnrolledSharedHost, HostEnrollment, HostRole,
};
use std::sync::Arc;
use uuid::Uuid;

const MACHINE_PREFIX: &str = "ap_machine_";
const ENROLLMENT_PREFIX: &str = "ap_enroll_";

fn opaque(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("{prefix}{}", hex::encode(bytes))
}

pub(crate) struct SharedHostMachinePolicy {
    pub draining: bool,
    pub max_sessions: i32,
    pub restart_generation: Option<i64>,
}

/// Validate machine authority within the controller operation's transaction.
/// The row lock serializes it with credential rotation and revocation.
pub(crate) fn authenticate_machine(
    conn: &mut PgConnection,
    bearer: &str,
) -> Result<Uuid, AppError> {
    if !bearer.starts_with(MACHINE_PREFIX) || bearer.len() != MACHINE_PREFIX.len() + 64 {
        return Err(AppError::Unauthorized);
    }
    hosts::table
        .filter(hosts::machine_token_hash.eq(crate::jwt::hash_token(bearer)))
        .for_update()
        .select(hosts::id)
        .first(conn)
        .optional()?
        .ok_or(AppError::Unauthorized)
}

pub(crate) fn authenticate_controller(
    conn: &mut PgConnection,
    host: Uuid,
    headers: &HeaderMap,
) -> Result<SharedHostMachinePolicy, AppError> {
    let bearer = crate::auth::bearer_token(headers).ok_or(AppError::Unauthorized)?;
    if authenticate_machine(conn, bearer)? != host {
        return Err(AppError::Unauthorized);
    }
    policy(conn, host)
}

fn policy(conn: &mut PgConnection, host: Uuid) -> Result<SharedHostMachinePolicy, AppError> {
    let (draining, max_sessions, restart, ack) = hosts::table
        .find(host)
        .select((
            hosts::draining,
            hosts::max_sessions,
            hosts::restart_generation,
            hosts::restart_ack_generation,
        ))
        .first::<(bool, i32, i64, i64)>(conn)?;
    Ok(SharedHostMachinePolicy {
        draining,
        max_sessions,
        restart_generation: (restart > ack).then_some(restart),
    })
}

pub(crate) fn record_machine_heartbeat(
    conn: &mut PgConnection,
    host: Uuid,
    version: &str,
    running: u32,
) -> Result<SharedHostMachinePolicy, AppError> {
    let version = crate::log_context::label(version);
    let running =
        i32::try_from(running).map_err(|_| AppError::BadRequest("Invalid worker count"))?;
    diesel::update(hosts::table.find(host))
        .set((
            hosts::last_seen_at.eq(Utc::now()),
            hosts::controller_version.eq(version),
            hosts::observed_running.eq(running),
        ))
        .execute(conn)?;
    policy(conn, host)
}

pub(super) fn enrolled(conn: &mut PgConnection, host: Uuid) -> QueryResult<bool> {
    hosts::table
        .find(host)
        .select(hosts::machine_token_hash.is_not_null())
        .first(conn)
}

pub(super) fn ready_to_retire(conn: &mut PgConnection, host: &Host) -> Result<(), AppError> {
    let enrolled = enrolled(conn, host.id)?;
    if !running_users(conn, host.id)?.is_empty()
        || (enrolled || host.recovery_required)
            && !(enrolled && host.draining && host.online() && host.observed_running == Some(0))
    {
        return Err(AppError::Conflict(
            "Drain the host and wait for all workloads to stop",
        ));
    }
    Ok(())
}

pub(super) fn issue_enrollment(
    conn: &mut PgConnection,
    host: Uuid,
    user: Uuid,
) -> Result<HostEnrollment, AppError> {
    conn.transaction(|conn| {
        let row = locked_host(conn, host)?;
        if require_access(conn, &row, user)?.role != HostRole::Owner {
            return Err(AppError::Forbidden);
        }
        if enrolled(conn, row.id)? || !row.draining {
            ready_to_retire(conn, &row)?;
        }
        let code = opaque(ENROLLMENT_PREFIX);
        let expires_at = Utc::now() + Duration::minutes(15);
        diesel::update(hosts::table.find(host))
            .set((
                hosts::enrollment_code_hash.eq(crate::jwt::hash_token(&code)),
                hosts::enrollment_expires_at.eq(expires_at),
            ))
            .execute(conn)?;
        Ok(HostEnrollment { code, expires_at })
    })
}

pub(super) fn redeem_enrollment(
    conn: &mut PgConnection,
    code: &str,
) -> Result<EnrolledSharedHost, AppError> {
    if !code.starts_with(ENROLLMENT_PREFIX) || code.len() != ENROLLMENT_PREFIX.len() + 64 {
        return Err(AppError::Unauthorized);
    }
    conn.transaction(|conn| {
        let (host_id, expires) = hosts::table
            .filter(hosts::enrollment_code_hash.eq(crate::jwt::hash_token(code)))
            .for_update()
            .select((hosts::id, hosts::enrollment_expires_at))
            .first::<(Uuid, Option<chrono::DateTime<Utc>>)>(conn)
            .optional()?
            .ok_or(AppError::Unauthorized)?;
        if expires.is_none_or(|deadline| deadline <= Utc::now()) {
            return Err(AppError::Unauthorized);
        }
        // Capacity and drain may have changed after the code was issued.
        let host = locked_host(conn, host_id)?;
        if enrolled(conn, host.id)? || !host.draining {
            ready_to_retire(conn, &host)?;
        }
        let machine_token = opaque(MACHINE_PREFIX);
        diesel::update(hosts::table.find(host_id))
            .set((
                hosts::enrollment_code_hash.eq(None::<String>),
                hosts::enrollment_expires_at.eq(None::<chrono::DateTime<Utc>>),
                hosts::last_seen_at.eq(None::<chrono::DateTime<Utc>>),
                hosts::observed_running.eq(None::<i32>),
                hosts::controller_version.eq(None::<String>),
                hosts::machine_token_hash.eq(crate::jwt::hash_token(&machine_token)),
            ))
            .execute(conn)?;
        Ok(EnrolledSharedHost {
            host_id,
            machine_token,
        })
    })
}

/// Retains the host ID and its assignment history but invalidates both ways
/// of obtaining machine authority.
pub(super) fn clear_enrollment(conn: &mut PgConnection, id: Uuid) -> QueryResult<()> {
    diesel::update(hosts::table.find(id))
        .set((
            hosts::enrollment_code_hash.eq(None::<String>),
            hosts::enrollment_expires_at.eq(None::<chrono::DateTime<Utc>>),
            hosts::last_seen_at.eq(None::<chrono::DateTime<Utc>>),
            hosts::observed_running.eq(None::<i32>),
            hosts::controller_version.eq(None::<String>),
            hosts::machine_token_hash.eq(None::<String>),
            hosts::restart_ack_generation.eq(hosts::restart_generation),
            hosts::recovery_required.eq(false),
        ))
        .execute(conn)?;
    Ok(())
}

pub(super) async fn create_enrollment(
    State(state): State<Arc<AppState>>,
    BrowserUserId(user): BrowserUserId,
    Path(host): Path<Uuid>,
) -> Result<impl IntoResponse, AppError> {
    let enrollment = state
        .with_db(move |conn| issue_enrollment(conn, host, user))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(enrollment)))
}

pub(super) async fn enroll(
    State(state): State<Arc<AppState>>,
    Json(request): Json<EnrollSharedHost>,
) -> Result<impl IntoResponse, AppError> {
    let enrolled = state
        .with_db(move |conn| redeem_enrollment(conn, &request.code))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(enrolled)))
}

pub(super) async fn revoke_machine(
    State(state): State<Arc<AppState>>,
    BrowserUserId(user): BrowserUserId,
    Path(host): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let affected = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let row = locked_host(conn, host)?;
                if require_access(conn, &row, user)?.role != HostRole::Owner {
                    return Err(AppError::Forbidden);
                }
                ready_to_retire(conn, &row)?;
                clear_enrollment(conn, host)?;
                Ok(super::control::roster(conn, &row)?
                    .into_keys()
                    .collect::<Vec<_>>())
            })
        })
        .await?;
    for user in affected {
        state
            .session_manager
            .broadcast_to_user(&user, shared::ServerToClient::LaunchersChanged);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn ack_restart(
    State(state): State<Arc<AppState>>,
    Path(host): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<AcknowledgeHostRestart>,
) -> Result<StatusCode, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                authenticate_controller(conn, host, &headers)?;
                let changed = diesel::update(
                    hosts::table
                        .find(host)
                        .filter(hosts::restart_generation.eq(request.generation)),
                )
                .set(hosts::restart_ack_generation.eq(request.generation))
                .execute(conn)?;
                if changed == 0 || request.generation <= 0 {
                    return Err(AppError::Conflict("Stale controller restart generation"));
                }
                Ok(StatusCode::NO_CONTENT)
            })
        })
        .await
}
