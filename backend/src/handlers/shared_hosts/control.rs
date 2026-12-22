use super::{machine, *};
use crate::auth::BrowserUserId;
use crate::handlers::websocket::SessionManager;
use crate::schema::{
    sessions, shared_host_sessions as workers, shared_host_transfer_offers as offers,
};
use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use shared::api::shared_hosts::*;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/shared-hosts", get(list).post(create))
        .route(
            "/api/shared-hosts/{host}/enrollment/revoke",
            post(emergency_revoke),
        )
        .route("/api/shared-hosts/enroll", post(machine::enroll))
        .route("/api/shared-hosts/organization", get(organization))
        .route(
            "/api/shared-hosts/organization/members/{user}",
            put(set_org_member).delete(remove_org_member),
        )
        .route("/api/shared-hosts/{host}/access", get(access))
        .route(
            "/api/shared-hosts/{host}/audience/preview",
            post(preview_audience),
        )
        .route("/api/shared-hosts/{host}/audience", put(set_audience))
        .route("/api/shared-hosts/{host}/grants", put(grant_email))
        .route(
            "/api/shared-hosts/{host}/grants/{user}",
            put(grant_user).delete(revoke_grant),
        )
        .route("/api/shared-hosts/transfers", get(transfers))
        .route("/api/shared-hosts/{host}/transfer", post(transfer))
        .route(
            "/api/shared-hosts/{host}/transfer/accept",
            post(accept_transfer),
        )
        .route("/api/shared-hosts/{host}/capacity", put(capacity))
        .route("/api/shared-hosts/{host}/drain", put(drain))
        .route(
            "/api/shared-hosts/{host}/enrollment",
            post(machine::create_enrollment).delete(machine::revoke_machine),
        )
        .route("/api/shared-hosts/{host}/restart", post(restart))
        .route(
            "/api/shared-hosts/{host}/restart/ack",
            post(machine::ack_restart),
        )
        .route("/api/shared-hosts/{host}/sessions", get(workloads))
        .route(
            "/api/shared-hosts/{host}/sessions/{session}/stop",
            post(stop_workload),
        )
}

fn owned(conn: &mut PgConnection, host: Uuid, actor: Uuid) -> Result<Host, AppError> {
    let host = locked_host(conn, host)?;
    if require_access(conn, &host, actor)?.role != HostRole::Owner {
        return Err(AppError::Forbidden);
    }
    Ok(host)
}

fn controlled(conn: &mut PgConnection, host: Uuid, actor: Uuid) -> Result<Host, AppError> {
    let host = locked_host(conn, host)?;
    if require_access(conn, &host, actor)?.role == HostRole::Member {
        return Err(AppError::Forbidden);
    }
    Ok(host)
}

pub(super) fn roster(
    conn: &mut PgConnection,
    host: &Host,
) -> QueryResult<BTreeMap<Uuid, Effective>> {
    let mut ids: BTreeSet<_> = host.owner_user_id.into_iter().collect();
    if let Some(organization) = host.organization_id {
        ids.extend(
            org_members::table
                .filter(org_members::organization_id.eq(organization))
                .select(org_members::user_id)
                .load::<Uuid>(conn)?,
        );
    }
    if host.audience() != HostAudience::Private {
        ids.extend(
            grants::table
                .filter(grants::host_id.eq(host.id))
                .select(grants::user_id)
                .load::<Uuid>(conn)?,
        );
    }
    let mut result = BTreeMap::new();
    for id in ids {
        if let Some(access) = effective_access(conn, host, id)? {
            result.insert(id, access);
        }
    }
    Ok(result)
}

#[derive(Default)]
struct Updates {
    users: BTreeSet<Uuid>,
    proxies: Vec<(Uuid, u64)>,
}

impl Updates {
    fn notify(self, manager: &SessionManager) {
        for (id, generation) in self.proxies {
            manager.terminate_shared_proxy(id, generation);
        }
        for user in self.users {
            manager.broadcast_to_user(&user, shared::ServerToClient::LaunchersChanged);
        }
    }
}

fn stop_worker(
    conn: &mut PgConnection,
    manager: &SessionManager,
    session: Uuid,
    updates: &mut Updates,
) -> QueryResult<()> {
    let generation = manager.current_connection_gen(&session);
    crate::db::session_lifecycle::pause(conn, session)?;
    if let Some(generation) = generation {
        updates.proxies.push((session, generation));
    }
    Ok(())
}

pub(super) async fn emergency_revoke(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let manager = state.session_manager.clone();
    let updates = state
        .with_db(move |conn| {
            conn.transaction::<_, AppError, _>(|conn| {
                let host = owned(conn, id, actor)?;
                diesel::update(hosts::table.find(id))
                    .set(hosts::draining.eq(true))
                    .execute(conn)?;
                let needs_recovery = machine::enrolled(conn, id)? || host.recovery_required;
                machine::clear_enrollment(conn, id)?;
                diesel::update(hosts::table.find(id))
                    .set(hosts::recovery_required.eq(needs_recovery))
                    .execute(conn)?;
                let mut updates = Updates {
                    users: roster(conn, &host)?.into_keys().collect(),
                    ..Updates::default()
                };
                let sessions = workers::table
                    .filter(workers::host_id.eq(id))
                    .filter(workers::desired_running.eq(true))
                    .order(workers::session_id)
                    .select(workers::session_id)
                    .load::<Uuid>(conn)?;
                for session in sessions {
                    stop_worker(conn, &manager, session, &mut updates)?;
                }
                Ok(updates)
            })
        })
        .await?;
    updates.notify(&state.session_manager);
    Ok(StatusCode::NO_CONTENT)
}

fn access_change(
    conn: &mut PgConnection,
    manager: &SessionManager,
    host: &Host,
    old: BTreeMap<Uuid, Effective>,
    new: &BTreeMap<Uuid, Effective>,
    on_revoke: RunningSessions,
    updates: &mut Updates,
) -> QueryResult<()> {
    if on_revoke == RunningSessions::Stop {
        let lost: Vec<_> = old
            .keys()
            .filter(|id| !new.contains_key(id))
            .copied()
            .collect();
        let sessions = workers::table
            .inner_join(sessions::table)
            .filter(workers::host_id.eq(host.id))
            .filter(workers::desired_running.eq(true))
            .filter(sessions::user_id.eq_any(lost))
            .select(workers::session_id)
            .order(workers::session_id)
            .load::<Uuid>(conn)?;
        for session in sessions {
            stop_worker(conn, manager, session, updates)?;
        }
    }
    updates
        .users
        .extend(old.into_keys().chain(new.keys().copied()));
    Ok(())
}

async fn list(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
) -> Result<Json<Vec<SharedHostInfo>>, AppError> {
    state
        .with_db(move |conn| {
            let hosts = hosts::table
                .select(Host::as_select())
                .order((hosts::name, hosts::id))
                .load::<Host>(conn)?;
            let mut items = Vec::new();
            for host in hosts {
                if let Some(access) = effective_access(conn, &host, actor)? {
                    items.push(host.info(conn, access)?);
                }
            }
            Ok(Json(items))
        })
        .await
}

fn capacity_value(max_sessions: u32) -> Result<i32, AppError> {
    if !(1..=MAX_SESSIONS).contains(&max_sessions) {
        return Err(AppError::BadRequest("Capacity must be between 1 and 1000"));
    }
    Ok(max_sessions as i32)
}

fn owner_columns(owner: HostOwner) -> (Option<Uuid>, Option<Uuid>) {
    match owner {
        HostOwner::User { id } => (Some(id), None),
        HostOwner::Organization { id } => (None, Some(id)),
    }
}

fn authorize_destination(
    conn: &mut PgConnection,
    actor: Uuid,
    owner: HostOwner,
    creating: bool,
) -> Result<(), AppError> {
    match owner {
        HostOwner::User { id } if (!creating || id == actor) && active_user(conn, id)? => Ok(()),
        HostOwner::Organization { id }
            if org_role(conn, actor, id)?.as_deref() == Some("admin") =>
        {
            Ok(())
        }
        _ => Err(AppError::Forbidden),
    }
}

async fn create(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Json(request): Json<CreateSharedHost>,
) -> Result<Json<SharedHostInfo>, AppError> {
    let name = request.name.trim().to_owned();
    if name.is_empty() || name.len() > 120 || name.chars().any(char::is_control) {
        return Err(AppError::BadRequest("Invalid shared host name"));
    }
    let capacity = capacity_value(request.max_sessions)?;
    let app = state.clone();
    let (item, users) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                authorize_destination(conn, actor, request.owner, true)?;
                let (user, organization) = owner_columns(request.owner);
                let host = diesel::insert_into(hosts::table)
                    .values((
                        hosts::name.eq(name),
                        hosts::owner_user_id.eq(user),
                        hosts::organization_id.eq(organization),
                        hosts::max_sessions.eq(capacity),
                    ))
                    .returning(Host::as_returning())
                    .get_result::<Host>(conn)?;
                let effective = require_access(conn, &host, actor)?;
                let item = host.info(conn, effective)?;
                Ok((
                    item,
                    roster(conn, &host)?.into_keys().collect::<BTreeSet<_>>(),
                ))
            })
        })
        .await?;
    Updates {
        users,
        ..Updates::default()
    }
    .notify(&app.session_manager);
    Ok(Json(item))
}

async fn access(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
) -> Result<Json<SharedHostAccess>, AppError> {
    state
        .with_db(move |conn| {
            let host = hosts::table
                .find(id)
                .select(Host::as_select())
                .first::<Host>(conn)
                .optional()?
                .ok_or(AppError::NotFound("Shared host not found"))?;
            let effective = require_access(conn, &host, actor)?;
            let host_info = host.info(conn, effective)?;
            let mut view = SharedHostAccess {
                host: host_info,
                grants: Vec::new(),
                inherited: Vec::new(),
            };
            if effective.role != HostRole::Owner {
                return Ok(Json(view));
            }
            let running = running_users(conn, id)?;
            let roles: BTreeMap<Uuid, String> = grants::table
                .filter(grants::host_id.eq(id))
                .select((grants::user_id, grants::role))
                .load::<(Uuid, String)>(conn)?
                .into_iter()
                .collect();
            for principal in principals(conn, &roles.keys().copied().collect::<Vec<_>>())? {
                let role = if roles
                    .get(&principal.id)
                    .is_some_and(|role| role == "manager")
                {
                    HostGrantRole::Manager
                } else {
                    HostGrantRole::Member
                };
                view.grants.push(HostGrantInfo {
                    remaining_access_source: remaining_access_source(conn, &host, principal.id)?,
                    running_sessions: running.get(&principal.id).copied().unwrap_or_default(),
                    principal,
                    role,
                });
            }
            let inherited = roster(conn, &host)?;
            let ids: Vec<_> = inherited
                .iter()
                .filter(|(_, effective)| {
                    matches!(
                        effective.source,
                        HostAccessSource::OrganizationAdmin
                            | HostAccessSource::OrganizationAudience
                    )
                })
                .map(|(id, _)| *id)
                .collect();
            for principal in principals(conn, &ids)? {
                if let Some(effective) = inherited.get(&principal.id) {
                    view.inherited.push(HostInheritedAccess {
                        running_sessions: running.get(&principal.id).copied().unwrap_or_default(),
                        principal,
                        source: effective.source,
                    });
                }
            }
            Ok(Json(view))
        })
        .await
}

fn check_audience(host: &Host, audience: HostAudience) -> Result<(), AppError> {
    if audience == HostAudience::Organization && host.organization_id.is_none() {
        return Err(AppError::BadRequest(
            "Organization audience requires organization ownership",
        ));
    }
    Ok(())
}

async fn preview_audience(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(host): Path<Uuid>,
    Json(request): Json<HostAudiencePreviewRequest>,
) -> Result<Json<HostAudiencePreview>, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let mut host = owned(conn, host, actor)?;
                check_audience(&host, request.audience)?;
                let before = roster(conn, &host)?;
                host.audience = audience_name(request.audience).into();
                let after = roster(conn, &host)?;
                let gained: Vec<_> = after
                    .keys()
                    .filter(|id| !before.contains_key(id))
                    .copied()
                    .collect();
                let lost: Vec<_> = before
                    .keys()
                    .filter(|id| !after.contains_key(id))
                    .copied()
                    .collect();
                let running = running_users(conn, host.id)?;
                Ok(Json(HostAudiencePreview {
                    gained: principals(conn, &gained)?,
                    lost: principals(conn, &lost)?,
                    lost_running_sessions: lost.iter().filter_map(|id| running.get(id)).sum(),
                }))
            })
        })
        .await
}

async fn manage(
    state: &Arc<AppState>,
    actor: Uuid,
    id: Uuid,
    on_revoke: RunningSessions,
    change: impl FnOnce(&mut PgConnection, &Host) -> Result<(), AppError> + Send + 'static,
) -> Result<StatusCode, AppError> {
    let manager = state.session_manager.clone();
    let updates = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let before = owned(conn, id, actor)?;
                let old = roster(conn, &before)?;
                change(conn, &before)?;
                let after = locked_host(conn, id)?;
                let new = roster(conn, &after)?;
                let mut updates = Updates::default();
                access_change(conn, &manager, &after, old, &new, on_revoke, &mut updates)?;
                Ok(updates)
            })
        })
        .await?;
    updates.notify(&state.session_manager);
    Ok(StatusCode::NO_CONTENT)
}

async fn set_audience(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
    Json(request): Json<SetHostAudience>,
) -> Result<StatusCode, AppError> {
    manage(&state, actor, id, request.on_revoke, move |conn, host| {
        check_audience(host, request.audience)?;
        diesel::update(hosts::table.find(id))
            .set(hosts::audience.eq(audience_name(request.audience)))
            .execute(conn)?;
        Ok(())
    })
    .await
}

fn write_grant(
    conn: &mut PgConnection,
    host: Uuid,
    user: Uuid,
    role: HostGrantRole,
) -> QueryResult<()> {
    diesel::insert_into(grants::table)
        .values((
            grants::host_id.eq(host),
            grants::user_id.eq(user),
            grants::role.eq(grant_name(role)),
        ))
        .on_conflict((grants::host_id, grants::user_id))
        .do_update()
        .set(grants::role.eq(grant_name(role)))
        .execute(conn)?;
    Ok(())
}

async fn grant_user(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path((host, user)): Path<(Uuid, Uuid)>,
    Json(request): Json<SetHostGrant>,
) -> Result<StatusCode, AppError> {
    manage(
        &state,
        actor,
        host,
        RunningSessions::KeepRunning,
        move |conn, _| {
            if !active_user(conn, user)? {
                return Err(AppError::NotFound("No account can be added"));
            }
            write_grant(conn, host, user, request.role)?;
            Ok(())
        },
    )
    .await
}

async fn grant_email(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(host): Path<Uuid>,
    Json(request): Json<GrantHostUser>,
) -> Result<Json<HostGrantInfo>, AppError> {
    use diesel::sql_types::Text;
    diesel::define_sql_function! { fn lower(value: Text) -> Text; }
    let (entry, updates) =
        state
            .with_db(move |conn| {
                conn.transaction(|conn| {
                    let host = owned(conn, host, actor)?;
                    let previous = roster(conn, &host)?;
                    let matches = users::table
                        .filter(lower(users::email).eq(request.email.trim().to_lowercase()))
                        .filter(users::disabled.eq(false))
                        .select(users::id)
                        .limit(2)
                        .load::<Uuid>(conn)?;
                    let [user] = matches.as_slice() else {
                        return Err(AppError::NotFound(
                            "No account with that email can be added",
                        ));
                    };
                    write_grant(conn, host.id, *user, request.role)?;
                    let principal = principals(conn, &[*user])?.into_iter().next().ok_or(
                        AppError::NotFound("No account with that email can be added"),
                    )?;
                    let running = running_users(conn, host.id)?
                        .get(user)
                        .copied()
                        .unwrap_or_default();
                    let updated = roster(conn, &host)?;
                    let users = previous.into_keys().chain(updated.into_keys()).collect();
                    Ok((
                        HostGrantInfo {
                            remaining_access_source: remaining_access_source(conn, &host, *user)?,
                            principal,
                            role: request.role,
                            running_sessions: running,
                        },
                        Updates {
                            users,
                            ..Updates::default()
                        },
                    ))
                })
            })
            .await?;
    updates.notify(&state.session_manager);
    Ok(Json(entry))
}

async fn revoke_grant(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path((host, user)): Path<(Uuid, Uuid)>,
    Query(request): Query<RevokeHostGrant>,
) -> Result<StatusCode, AppError> {
    manage(&state, actor, host, request.on_revoke, move |conn, _| {
        diesel::delete(grants::table.find((host, user))).execute(conn)?;
        Ok(())
    })
    .await
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = offers)]
struct TransferOffer {
    host_id: Uuid,
    offer_id: Uuid,
    requested_by: Uuid,
    recipient_user_id: Option<Uuid>,
    recipient_org_id: Option<Uuid>,
    expires_at: DateTime<Utc>,
}

impl TransferOffer {
    fn recipient(&self) -> Result<HostOwner, AppError> {
        match (self.recipient_user_id, self.recipient_org_id) {
            (Some(id), None) => Ok(HostOwner::User { id }),
            (None, Some(id)) => Ok(HostOwner::Organization { id }),
            _ => Err(AppError::Internal("Invalid transfer recipient".into())),
        }
    }
}

// Serialize recipient membership with offer creation and acceptance. Organization
// membership edits acquire this lock before any shared-host locks.
fn lock_organization(conn: &mut PgConnection) -> QueryResult<Uuid> {
    org::table.select(org::id).for_update().first(conn)
}

pub(super) fn offer_transfer(
    conn: &mut PgConnection,
    host: &Host,
    actor: Uuid,
    recipient: HostOwner,
) -> Result<Uuid, AppError> {
    if host.owner()? == recipient {
        return Err(AppError::Conflict(
            "Recipient already owns this shared host",
        ));
    }
    let recipient_exists = match recipient {
        HostOwner::User { id } => active_user(conn, id)?,
        HostOwner::Organization { id } => org::table
            .find(id)
            .select(org::id)
            .first::<Uuid>(conn)
            .optional()?
            .is_some(),
    };
    if !recipient_exists {
        return Err(AppError::NotFound("Transfer recipient not found"));
    }
    let (user, organization) = owner_columns(recipient);
    let offer = Uuid::new_v4();
    let values = (
        offers::offer_id.eq(offer),
        offers::requested_by.eq(actor),
        offers::recipient_user_id.eq(user),
        offers::recipient_org_id.eq(organization),
        offers::expires_at.eq(Utc::now() + Duration::hours(24)),
    );
    diesel::insert_into(offers::table)
        .values((offers::host_id.eq(host.id), values))
        .on_conflict(offers::host_id)
        .do_update()
        .set(values)
        .execute(conn)?;
    Ok(offer)
}

async fn transfer(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
    Json(request): Json<TransferSharedHost>,
) -> Result<StatusCode, AppError> {
    let updates = state
        .with_db(move |conn| {
            conn.transaction::<_, AppError, _>(|conn| {
                lock_organization(conn)?;
                let host = owned(conn, id, actor)?;
                offer_transfer(conn, &host, actor, request.to)?;
                let users = match request.to {
                    HostOwner::User { id } => BTreeSet::from([id]),
                    HostOwner::Organization { id } => org_members::table
                        .filter(org_members::organization_id.eq(id))
                        .filter(org_members::role.eq("admin"))
                        .select(org_members::user_id)
                        .load::<Uuid>(conn)?
                        .into_iter()
                        .collect(),
                };
                Ok(Updates {
                    users,
                    ..Updates::default()
                })
            })
        })
        .await?;
    updates.notify(&state.session_manager);
    Ok(StatusCode::ACCEPTED)
}

async fn transfers(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
) -> Result<Json<Vec<SharedHostTransferOffer>>, AppError> {
    state
        .with_db(move |conn| {
            if !active_user(conn, actor)? {
                return Err(AppError::Forbidden);
            }
            let organizations = org_members::table
                .filter(org_members::user_id.eq(actor))
                .filter(org_members::role.eq("admin"))
                .select(org_members::organization_id.nullable());
            let rows = offers::table
                .filter(offers::expires_at.gt(Utc::now()))
                .filter(
                    offers::recipient_user_id
                        .eq(actor)
                        .or(offers::recipient_org_id.eq_any(organizations)),
                )
                .select(TransferOffer::as_select())
                .load::<TransferOffer>(conn)?;
            let mut result = Vec::with_capacity(rows.len());
            for offer in rows {
                let host = hosts::table
                    .find(offer.host_id)
                    .select(Host::as_select())
                    .first(conn)
                    .optional()?;
                if let Some(host) = host {
                    result.push(SharedHostTransferOffer {
                        offer_id: offer.offer_id,
                        host_id: host.id,
                        from: host.owner()?,
                        host_name: host.name,
                        to: offer.recipient()?,
                        expires_at: offer.expires_at,
                    });
                }
            }
            Ok(Json(result))
        })
        .await
}

pub(super) fn transfer_owner(
    conn: &mut PgConnection,
    host: &Host,
    actor: Uuid,
    offer_id: Uuid,
) -> Result<(), AppError> {
    let offer = offers::table
        .find(host.id)
        .filter(offers::offer_id.eq(offer_id))
        .filter(offers::expires_at.gt(Utc::now()))
        .select(TransferOffer::as_select())
        .first(conn)
        .optional()?
        .ok_or(AppError::NotFound("Transfer offer not found"))?;
    let recipient = offer.recipient()?;
    authorize_destination(conn, actor, recipient, true)?;
    if !active_user(conn, actor)?
        || require_access(conn, host, offer.requested_by)?.role != HostRole::Owner
    {
        return Err(AppError::Forbidden);
    }
    if !host.draining {
        return Err(AppError::Conflict(
            "Drain the shared host before transferring it",
        ));
    }
    machine::ready_to_retire(conn, host)?;
    let (user, organization) = owner_columns(recipient);
    machine::clear_enrollment(conn, host.id)?;
    diesel::delete(grants::table.filter(grants::host_id.eq(host.id))).execute(conn)?;
    diesel::update(hosts::table.find(host.id))
        .set((
            hosts::owner_user_id.eq(user),
            hosts::organization_id.eq(organization),
            hosts::audience.eq(audience_name(HostAudience::Private)),
        ))
        .execute(conn)?;
    diesel::delete(offers::table.find(host.id)).execute(conn)?;
    Ok(())
}

async fn accept_transfer(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
    Json(request): Json<AcceptSharedHostTransfer>,
) -> Result<StatusCode, AppError> {
    let updates = state
        .with_db(move |conn| {
            conn.transaction::<_, AppError, _>(|conn| {
                lock_organization(conn)?;
                let host = locked_host(conn, id)?;
                let old = roster(conn, &host)?;
                transfer_owner(conn, &host, actor, request.offer_id)?;
                let updated = locked_host(conn, id)?;
                let new = roster(conn, &updated)?;
                Ok(Updates {
                    users: old.into_keys().chain(new.into_keys()).collect(),
                    ..Updates::default()
                })
            })
        })
        .await?;
    updates.notify(&state.session_manager);
    Ok(StatusCode::NO_CONTENT)
}

async fn control(
    state: &Arc<AppState>,
    actor: Uuid,
    id: Uuid,
    change: impl FnOnce(&mut PgConnection, &Host) -> Result<(), AppError> + Send + 'static,
) -> Result<(), AppError> {
    let users = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let host = controlled(conn, id, actor)?;
                change(conn, &host)?;
                Ok(roster(conn, &host)?.into_keys().collect())
            })
        })
        .await?;
    Updates {
        users,
        ..Updates::default()
    }
    .notify(&state.session_manager);
    Ok(())
}

async fn capacity(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
    Json(request): Json<SetHostCapacity>,
) -> Result<StatusCode, AppError> {
    let value = capacity_value(request.max_sessions)?;
    control(&state, actor, id, move |conn, _| {
        diesel::update(hosts::table.find(id))
            .set(hosts::max_sessions.eq(value))
            .execute(conn)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn drain(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
    Json(request): Json<SetHostDrain>,
) -> Result<StatusCode, AppError> {
    control(&state, actor, id, move |conn, host| {
        if !request.draining && host.recovery_required {
            machine::ready_to_retire(conn, host)?;
        }
        diesel::update(hosts::table.find(id))
            .set((
                hosts::draining.eq(request.draining),
                hosts::recovery_required.eq(host.recovery_required && request.draining),
            ))
            .execute(conn)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn restart(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    control(&state, actor, id, move |conn, _| {
        diesel::update(hosts::table.find(id))
            .set(hosts::restart_generation.eq(hosts::restart_generation + 1_i64))
            .execute(conn)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::ACCEPTED)
}

async fn workloads(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<SharedHostSessionInfo>>, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                controlled(conn, id, actor)?;
                let rows = workers::table
                    .inner_join(sessions::table)
                    .filter(workers::host_id.eq(id))
                    .filter(
                        workers::desired_running
                            .eq(true)
                            .or(workers::phase.eq_any(["stopping", "failed"])),
                    )
                    .select((
                        sessions::id,
                        sessions::user_id,
                        sessions::created_at,
                        sessions::agent_type,
                        workers::phase,
                        workers::failure_reason,
                    ))
                    .order((
                        workers::desired_running.desc(),
                        workers::phase.eq("stopping").desc(),
                        sessions::updated_at.desc(),
                    ))
                    .limit(1100)
                    .load::<(
                        Uuid,
                        Uuid,
                        chrono::NaiveDateTime,
                        String,
                        String,
                        Option<String>,
                    )>(conn)?;
                let users = principals(
                    conn,
                    &rows
                        .iter()
                        .map(|(_, user, _, _, _, _)| *user)
                        .collect::<Vec<_>>(),
                )?
                .into_iter()
                .map(|principal| (principal.id, principal))
                .collect::<BTreeMap<_, _>>();
                Ok(Json(
                    rows.into_iter()
                        .filter_map(
                            |(session_id, user, started_at, agent, phase, failure_reason)| {
                                Some(SharedHostSessionInfo {
                                    session_id,
                                    started_by: users.get(&user)?.clone(),
                                    started_at,
                                    agent_type: shared::AgentType::parse_or_default(&agent),
                                    phase,
                                    failure_reason,
                                })
                            },
                        )
                        .collect(),
                ))
            })
        })
        .await
}

async fn stop_workload(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path((host, session)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AppError> {
    let manager = state.session_manager.clone();
    let updates = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let host = controlled(conn, host, actor)?;
                let exists = diesel::select(diesel::dsl::exists(
                    workers::table
                        .find(session)
                        .filter(workers::host_id.eq(host.id)),
                ))
                .get_result::<bool>(conn)?;
                if !exists {
                    return Err(AppError::NotFound("Shared workload not found"));
                }
                let mut updates = Updates {
                    users: roster(conn, &host)?.into_keys().collect(),
                    ..Updates::default()
                };
                stop_worker(conn, &manager, session, &mut updates)?;
                Ok(updates)
            })
        })
        .await?;
    updates.notify(&state.session_manager);
    Ok(StatusCode::NO_CONTENT)
}

fn platform_admin(conn: &mut PgConnection, actor: Uuid) -> QueryResult<bool> {
    users::table.find(actor).select(users::is_admin).first(conn)
}

async fn organization(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
) -> Result<Json<SharedHostOrganization>, AppError> {
    state
        .with_db(move |conn| {
            let (id, name) = org::table
                .select((org::id, org::name))
                .first::<(Uuid, String)>(conn)?;
            let can_manage_members = platform_admin(conn, actor)?;
            let role = org_role(conn, actor, id)?.as_deref().map(organization_role);
            let mut members = Vec::new();
            if can_manage_members {
                let roles: BTreeMap<_, _> = org_members::table
                    .filter(org_members::organization_id.eq(id))
                    .select((org_members::user_id, org_members::role))
                    .load::<(Uuid, String)>(conn)?
                    .into_iter()
                    .collect();
                for principal in principals(conn, &roles.keys().copied().collect::<Vec<_>>())? {
                    if let Some(role) = roles.get(&principal.id) {
                        members.push(HostOrganizationMember {
                            principal,
                            role: organization_role(role),
                        });
                    }
                }
            }
            Ok(Json(SharedHostOrganization {
                id,
                name,
                role,
                can_manage_members,
                members,
            }))
        })
        .await
}

fn organization_role(value: &str) -> HostOrganizationRole {
    if value == "admin" {
        HostOrganizationRole::Admin
    } else {
        HostOrganizationRole::Member
    }
}

async fn edit_org(
    state: &Arc<AppState>,
    actor: Uuid,
    user: Uuid,
    role: Option<HostOrganizationRole>,
    on_revoke: RunningSessions,
) -> Result<StatusCode, AppError> {
    let manager = state.session_manager.clone();
    let updates = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                if !platform_admin(conn, actor)? {
                    return Err(AppError::Forbidden);
                }
                let organization = lock_organization(conn)?;
                let hosts = hosts::table
                    .filter(hosts::organization_id.eq(organization))
                    .order(hosts::id)
                    .for_update()
                    .select(Host::as_select())
                    .load::<Host>(conn)?;
                let old = hosts
                    .iter()
                    .map(|host| roster(conn, host))
                    .collect::<QueryResult<Vec<_>>>()?;
                if let Some(role) = role {
                    if !active_user(conn, user)? {
                        return Err(AppError::NotFound("Account cannot be added"));
                    }
                    let role = match role {
                        HostOrganizationRole::Admin => "admin",
                        HostOrganizationRole::Member => "member",
                    };
                    diesel::insert_into(org_members::table)
                        .values((
                            org_members::organization_id.eq(organization),
                            org_members::user_id.eq(user),
                            org_members::role.eq(role),
                        ))
                        .on_conflict((org_members::organization_id, org_members::user_id))
                        .do_update()
                        .set(org_members::role.eq(role))
                        .execute(conn)?;
                } else {
                    diesel::delete(org_members::table.find((organization, user))).execute(conn)?;
                }
                let mut updates = Updates::default();
                updates.users.insert(user);
                for (host, before) in hosts.iter().zip(old) {
                    let after = roster(conn, host)?;
                    access_change(
                        conn,
                        &manager,
                        host,
                        before,
                        &after,
                        on_revoke,
                        &mut updates,
                    )?;
                }
                Ok(updates)
            })
        })
        .await?;
    updates.notify(&state.session_manager);
    Ok(StatusCode::NO_CONTENT)
}

async fn set_org_member(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(user): Path<Uuid>,
    Json(request): Json<SetHostOrganizationMember>,
) -> Result<StatusCode, AppError> {
    edit_org(&state, actor, user, Some(request.role), request.on_revoke).await
}

async fn remove_org_member(
    State(state): State<Arc<AppState>>,
    BrowserUserId(actor): BrowserUserId,
    Path(user): Path<Uuid>,
    Query(request): Query<RevokeHostGrant>,
) -> Result<StatusCode, AppError> {
    edit_org(&state, actor, user, None, request.on_revoke).await
}
