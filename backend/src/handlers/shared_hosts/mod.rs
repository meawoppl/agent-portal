//! Authorization and durable management of isolated shared computers.
mod control;
mod machine;
#[cfg(test)]
mod tests;

pub(crate) use control::routes;
pub(crate) use machine::{authenticate_controller, record_machine_heartbeat};

use crate::errors::AppError;
use crate::schema::{
    shared_host_grants as grants, shared_host_org_members as org_members,
    shared_host_organization as org, shared_hosts as hosts, users,
};
use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use shared::api::shared_hosts::{
    HostAccessSource, HostAudience, HostGrantRole, HostLaunchBlock, HostOwner, HostPrincipal,
    HostRole, SharedHostInfo,
};
use std::collections::BTreeMap;
use uuid::Uuid;

const MAX_SESSIONS: u32 = 1000;

#[derive(Clone, Debug, Queryable, Selectable)]
#[diesel(table_name = hosts)]
struct Host {
    id: Uuid,
    name: String,
    owner_user_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    audience: String,
    max_sessions: i32,
    draining: bool,
    last_seen_at: Option<DateTime<Utc>>,
    observed_running: Option<i32>,
    controller_version: Option<String>,
    recovery_required: bool,
}

impl Host {
    fn owner(&self) -> Result<HostOwner, AppError> {
        match (self.owner_user_id, self.organization_id) {
            (Some(id), None) => Ok(HostOwner::User { id }),
            (None, Some(id)) => Ok(HostOwner::Organization { id }),
            _ => Err(AppError::Internal(
                "Shared host has invalid ownership".into(),
            )),
        }
    }

    fn audience(&self) -> HostAudience {
        match self.audience.as_str() {
            "organization" => HostAudience::Organization,
            "selected" => HostAudience::Selected,
            _ => HostAudience::Private,
        }
    }

    fn online(&self) -> bool {
        self.last_seen_at
            .is_some_and(|seen| seen >= Utc::now() - Duration::seconds(90))
    }

    fn info(&self, conn: &mut PgConnection, access: Effective) -> Result<SharedHostInfo, AppError> {
        let owner = self.owner()?;
        let owner_display = match owner {
            HostOwner::User { id } => users::table
                .find(id)
                .select((users::nickname, users::name, users::email))
                .first::<(Option<String>, Option<String>, String)>(conn)
                .map(|(nickname, name, email)| {
                    crate::handlers::helpers::display_name(
                        nickname.as_deref(),
                        name.as_deref(),
                        &email,
                    )
                })?,
            HostOwner::Organization { id } => org::table.find(id).select(org::name).first(conn)?,
        };
        let running = running_users(conn, self.id)?.values().copied().sum();
        let max_sessions = self.max_sessions as u32;
        let online = self.online() && machine::enrolled(conn, self.id)?;
        let ineligible_reason = if self.draining {
            Some(HostLaunchBlock::Draining)
        } else if !online {
            Some(HostLaunchBlock::Offline)
        } else if running >= max_sessions {
            Some(HostLaunchBlock::AtCapacity)
        } else {
            None
        };
        Ok(SharedHostInfo {
            id: self.id,
            name: self.name.clone(),
            owner,
            owner_display,
            audience: self.audience(),
            role: access.role,
            access_source: access.source,
            online,
            running,
            observed_running: self.observed_running.map(|value| value as u32),
            controller_version: self.controller_version.clone(),
            max_sessions,
            draining: self.draining,
            can_launch: ineligible_reason.is_none(),
            ineligible_reason,
            can_manage_access: access.role == HostRole::Owner,
            can_control: access.role != HostRole::Member,
        })
    }
}

#[derive(Clone, Copy)]
struct Effective {
    role: HostRole,
    source: HostAccessSource,
}

fn audience_name(audience: HostAudience) -> &'static str {
    match audience {
        HostAudience::Private => "private",
        HostAudience::Selected => "selected",
        HostAudience::Organization => "organization",
    }
}

fn grant_name(role: HostGrantRole) -> &'static str {
    match role {
        HostGrantRole::Manager => "manager",
        HostGrantRole::Member => "member",
    }
}

fn org_role(
    conn: &mut PgConnection,
    user: Uuid,
    organization: Uuid,
) -> QueryResult<Option<String>> {
    org_members::table
        .find((organization, user))
        .select(org_members::role)
        .first(conn)
        .optional()
}

fn active_user(conn: &mut PgConnection, user: Uuid) -> QueryResult<bool> {
    diesel::select(diesel::dsl::exists(
        users::table.find(user).filter(users::disabled.eq(false)),
    ))
    .get_result(conn)
}

fn effective_access(
    conn: &mut PgConnection,
    host: &Host,
    user: Uuid,
) -> QueryResult<Option<Effective>> {
    resolve_access(conn, host, user, true)
}

fn remaining_access_source(
    conn: &mut PgConnection,
    host: &Host,
    user: Uuid,
) -> QueryResult<Option<HostAccessSource>> {
    Ok(resolve_access(conn, host, user, false)?.map(|access| access.source))
}

fn resolve_access(
    conn: &mut PgConnection,
    host: &Host,
    user: Uuid,
    include_direct_grant: bool,
) -> QueryResult<Option<Effective>> {
    if !active_user(conn, user)? {
        return Ok(None);
    }
    if host.owner_user_id == Some(user) {
        return Ok(Some(Effective {
            role: HostRole::Owner,
            source: HostAccessSource::Owner,
        }));
    }
    let membership = match host.organization_id {
        Some(organization) => org_role(conn, user, organization)?,
        None => None,
    };
    if membership.as_deref() == Some("admin") {
        return Ok(Some(Effective {
            role: HostRole::Owner,
            source: HostAccessSource::OrganizationAdmin,
        }));
    }
    if include_direct_grant && host.audience() != HostAudience::Private {
        let role: Option<String> = grants::table
            .find((host.id, user))
            .select(grants::role)
            .first(conn)
            .optional()?;
        if let Some(role) = role {
            return Ok(Some(Effective {
                role: if role == "manager" {
                    HostRole::Manager
                } else {
                    HostRole::Member
                },
                source: HostAccessSource::DirectGrant,
            }));
        }
    }
    if host.audience() == HostAudience::Organization && membership.is_some() {
        return Ok(Some(Effective {
            role: HostRole::Member,
            source: HostAccessSource::OrganizationAudience,
        }));
    }
    Ok(None)
}

fn locked_host(conn: &mut PgConnection, id: Uuid) -> Result<Host, AppError> {
    hosts::table
        .find(id)
        .for_update()
        .select(Host::as_select())
        .first(conn)
        .optional()?
        .ok_or(AppError::NotFound("Shared host not found"))
}

fn require_access(conn: &mut PgConnection, host: &Host, user: Uuid) -> Result<Effective, AppError> {
    effective_access(conn, host, user)?.ok_or(AppError::NotFound("Shared host not found"))
}

pub(crate) struct SharedHostAdmission {
    pub max_sessions: i32,
}

/// The caller holds this row lock through capacity checking and reservation.
pub(crate) fn authorize_launch(
    conn: &mut PgConnection,
    user: Uuid,
    host: Uuid,
) -> Result<SharedHostAdmission, AppError> {
    let host = locked_host(conn, host)?;
    require_access(conn, &host, user)?;
    if host.draining {
        return Err(AppError::Conflict("Shared host is draining"));
    }
    if !host.online() || !machine::enrolled(conn, host.id)? {
        return Err(AppError::Conflict("Shared host is offline"));
    }
    Ok(SharedHostAdmission {
        max_sessions: host.max_sessions,
    })
}

/// Claim and retry must check live eligibility even for an existing reservation.
/// Drain is an admission gate and does not affect an existing execution's access.
pub(crate) fn authorize_worker_user(
    conn: &mut PgConnection,
    user: Uuid,
    host: Uuid,
) -> Result<(), AppError> {
    let host = locked_host(conn, host)?;
    require_access(conn, &host, user)?;
    Ok(())
}

#[derive(QueryableByName)]
struct RunningOwner {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    total: i64,
}

fn running_users(conn: &mut PgConnection, host: Uuid) -> QueryResult<BTreeMap<Uuid, u32>> {
    let rows = diesel::sql_query(
        "SELECT sessions.user_id, count(*) AS total
         FROM shared_host_sessions AS worker JOIN sessions ON sessions.id = worker.session_id
         WHERE worker.host_id = $1 AND (worker.desired_running OR worker.phase = 'stopping') GROUP BY sessions.user_id",
    )
    .bind::<diesel::sql_types::Uuid, _>(host)
    .load::<RunningOwner>(conn)?;
    Ok(rows
        .into_iter()
        .map(|row| (row.user_id, row.total as u32))
        .collect())
}

fn principals(conn: &mut PgConnection, ids: &[Uuid]) -> QueryResult<Vec<HostPrincipal>> {
    users::table
        .filter(users::id.eq_any(ids))
        .select((users::id, users::nickname, users::name, users::email))
        .order(users::id)
        .load::<(Uuid, Option<String>, Option<String>, String)>(conn)
        .map(|rows| {
            rows.into_iter()
                .map(|(id, nickname, name, email)| HostPrincipal {
                    id,
                    display: crate::handlers::helpers::display_name(
                        nickname.as_deref(),
                        name.as_deref(),
                        &email,
                    ),
                })
                .collect()
        })
}
