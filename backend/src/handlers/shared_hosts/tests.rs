use super::*;
use crate::handlers::websocket::SessionManager;
use crate::schema::{proxy_auth_tokens as tokens, sessions, shared_host_sessions as workers};
use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};
use diesel::connection::SimpleConnection;

fn create_host(conn: &mut PgConnection, owner: HostOwner, audience: HostAudience) -> Uuid {
    let (user, org) = match owner {
        HostOwner::User { id } => (Some(id), None),
        HostOwner::Organization { id } => (None, Some(id)),
    };
    diesel::insert_into(hosts::table)
        .values((
            hosts::name.eq("test shared host"),
            hosts::owner_user_id.eq(user),
            hosts::organization_id.eq(org),
            hosts::audience.eq(audience_name(audience)),
            hosts::max_sessions.eq(2),
        ))
        .returning(hosts::id)
        .get_result(conn)
        .unwrap()
}

#[test]
fn audiences_and_direct_grants_are_live_and_never_share_a_transcript() {
    let Some(pool) = shared_pool() else { return };
    pool.get()
        .unwrap()
        .test_transaction::<_, AppError, _>(|conn| {
            let owner = insert_user(conn, "shared-owner");
            let manager = insert_user(conn, "shared-manager");
            let member = insert_user(conn, "shared-org-member");
            let outsider = insert_user(conn, "shared-explicit");
            let organization = org::table.select(org::id).first::<Uuid>(conn)?;
            diesel::insert_into(org_members::table)
                .values([
                    (
                        org_members::organization_id.eq(organization),
                        org_members::user_id.eq(owner.id),
                        org_members::role.eq("admin"),
                    ),
                    (
                        org_members::organization_id.eq(organization),
                        org_members::user_id.eq(member.id),
                        org_members::role.eq("member"),
                    ),
                ])
                .execute(conn)?;
            let host = create_host(
                conn,
                HostOwner::Organization { id: organization },
                HostAudience::Private,
            );
            assert!(matches!(
                authorize_launch(conn, owner.id, host),
                Err(AppError::Conflict(_))
            ));
            let enrollment = machine::issue_enrollment(conn, host, owner.id)?;
            machine::redeem_enrollment(conn, &enrollment.code)?;
            machine::record_machine_heartbeat(conn, host, "test-controller", 0)?;
            for (id, role) in [
                (manager.id, "manager"),
                (outsider.id, "member"),
                (member.id, "member"),
                (owner.id, "member"),
            ] {
                diesel::insert_into(grants::table)
                    .values((
                        grants::host_id.eq(host),
                        grants::user_id.eq(id),
                        grants::role.eq(role),
                    ))
                    .execute(conn)?;
            }
            let mut row = locked_host(conn, host)?;
            assert_eq!(
                require_access(conn, &row, owner.id)?.source,
                HostAccessSource::OrganizationAdmin
            );
            for id in [member.id, manager.id, outsider.id] {
                assert!(authorize_launch(conn, id, host).is_err());
            }
            diesel::update(hosts::table.find(host))
                .set(hosts::audience.eq("selected"))
                .execute(conn)?;
            row = locked_host(conn, host)?;
            let manager_access = require_access(conn, &row, manager.id)?;
            assert_eq!(manager_access.role, HostRole::Manager);
            assert_eq!(manager_access.source, HostAccessSource::DirectGrant);
            assert!(matches!(
                super::machine::issue_enrollment(conn, host, manager.id),
                Err(AppError::Forbidden)
            ));
            assert!(authorize_launch(conn, outsider.id, host).is_ok());
            assert_eq!(remaining_access_source(conn, &row, member.id)?, None);
            diesel::update(hosts::table.find(host))
                .set(hosts::audience.eq("organization"))
                .execute(conn)?;
            row = locked_host(conn, host)?;
            assert_eq!(
                require_access(conn, &row, member.id)?.source,
                HostAccessSource::DirectGrant
            );
            assert_eq!(
                remaining_access_source(conn, &row, member.id)?,
                Some(HostAccessSource::OrganizationAudience)
            );
            assert_eq!(remaining_access_source(conn, &row, outsider.id)?, None);
            assert_eq!(
                remaining_access_source(conn, &row, owner.id)?,
                Some(HostAccessSource::OrganizationAdmin)
            );
            diesel::delete(grants::table.find((host, member.id))).execute(conn)?;
            assert_eq!(
                require_access(conn, &row, member.id)?.source,
                HostAccessSource::OrganizationAudience
            );
            let session = insert_session(conn, owner.id, "shared private transcript");
            assert!(crate::handlers::session_access::verify_session_reader(
                conn, session.id, manager.id
            )
            .is_err());
            diesel::update(users::table.find(outsider.id))
                .set(users::disabled.eq(true))
                .execute(conn)?;
            assert!(authorize_launch(conn, outsider.id, host).is_err());
            diesel::update(hosts::table.find(host))
                .set(hosts::draining.eq(true))
                .execute(conn)?;
            assert!(matches!(
                authorize_launch(conn, owner.id, host),
                Err(AppError::Conflict(_))
            ));
            Ok(())
        });
}

#[test]
fn transfer_serializes_with_admission_and_retires_old_machine_authority() {
    let Some(pool) = shared_pool() else { return };
    let mut conn = pool.get().unwrap();
    let old_owner = insert_user(&mut conn, "shared-old-owner");
    let new_owner = insert_user(&mut conn, "shared-new-owner");
    let id = create_host(
        &mut conn,
        HostOwner::User { id: old_owner.id },
        HostAudience::Selected,
    );
    diesel::insert_into(grants::table)
        .values((
            grants::host_id.eq(id),
            grants::user_id.eq(new_owner.id),
            grants::role.eq("manager"),
        ))
        .execute(&mut conn)
        .unwrap();
    let first = machine::issue_enrollment(&mut conn, id, old_owner.id).unwrap();
    let enrolled = machine::redeem_enrollment(&mut conn, &first.code).unwrap();
    assert!(matches!(
        machine::redeem_enrollment(&mut conn, &first.code),
        Err(AppError::Unauthorized)
    ));
    diesel::update(hosts::table.find(id))
        .set(hosts::draining.eq(true))
        .execute(&mut conn)
        .unwrap();
    machine::record_machine_heartbeat(&mut conn, id, "test-controller", 0).unwrap();
    let outstanding = machine::issue_enrollment(&mut conn, id, old_owner.id).unwrap();
    conn.transaction::<_, AppError, _>(|conn| {
        let host = locked_host(conn, id)?;
        let offer = control::offer_transfer(
            conn,
            &host,
            old_owner.id,
            HostOwner::User { id: new_owner.id },
        )?;
        assert!(matches!(
            control::transfer_owner(conn, &host, old_owner.id, offer),
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            control::transfer_owner(conn, &host, new_owner.id, Uuid::new_v4()),
            Err(AppError::NotFound(_))
        ));
        assert_eq!(
            require_access(conn, &host, new_owner.id)?.role,
            HostRole::Manager
        );
        control::transfer_owner(conn, &host, new_owner.id, offer)?;
        let pool = pool.clone();
        let blocked = std::thread::spawn(move || {
            pool.get().unwrap().transaction::<_, AppError, _>(|conn| {
                conn.batch_execute("SET LOCAL lock_timeout TO '100ms'")?;
                authorize_launch(conn, old_owner.id, id).map(|_| ())
            })
        })
        .join()
        .unwrap();
        assert!(matches!(blocked, Err(AppError::DbQuery(_))));
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        machine::authenticate_machine(&mut conn, &enrolled.machine_token),
        Err(AppError::Unauthorized)
    ));
    assert!(matches!(
        machine::redeem_enrollment(&mut conn, &outstanding.code),
        Err(AppError::Unauthorized)
    ));
    assert_eq!(
        locked_host(&mut conn, id).unwrap().audience(),
        HostAudience::Private
    );
    assert_eq!(
        grants::table
            .filter(grants::host_id.eq(id))
            .count()
            .get_result::<i64>(&mut conn)
            .unwrap(),
        0
    );
    assert!(machine::issue_enrollment(&mut conn, id, old_owner.id).is_err());
    let enrollment = machine::issue_enrollment(&mut conn, id, new_owner.id).unwrap();
    let recipient_machine = machine::redeem_enrollment(&mut conn, &enrollment.code).unwrap();
    assert_eq!(
        machine::authenticate_machine(&mut conn, &recipient_machine.machine_token).unwrap(),
        id
    );
    assert!(matches!(
        authorize_launch(&mut conn, new_owner.id, id),
        Err(AppError::Conflict(_))
    ));
    diesel::update(hosts::table.find(id))
        .set(hosts::draining.eq(false))
        .execute(&mut conn)
        .unwrap();
    assert!(matches!(
        authorize_launch(&mut conn, new_owner.id, id),
        Err(AppError::Conflict(_))
    ));
    machine::record_machine_heartbeat(&mut conn, id, "test-controller", 0).unwrap();
    assert!(authorize_launch(&mut conn, new_owner.id, id).is_ok());
    assert!(authorize_launch(&mut conn, old_owner.id, id).is_err());
    diesel::delete(hosts::table.find(id))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(users::table.filter(users::id.eq_any([old_owner.id, new_owner.id])))
        .execute(&mut conn)
        .unwrap();
}

fn assignment(conn: &mut PgConnection, host: Uuid, session: &crate::models::Session) -> Uuid {
    let token = diesel::insert_into(tokens::table)
        .values((
            tokens::user_id.eq(session.user_id),
            tokens::session_id.eq(session.id),
            tokens::name.eq("test shared worker"),
            tokens::token_hash.eq(Uuid::new_v4().to_string()),
        ))
        .returning(tokens::id)
        .get_result::<Uuid>(conn)
        .unwrap();
    diesel::insert_into(workers::table)
        .values((
            workers::session_id.eq(session.id),
            workers::host_id.eq(host),
            workers::phase.eq("running"),
            workers::token_id.eq(token),
        ))
        .execute(conn)
        .unwrap();
    token
}

#[tokio::test]
async fn close_and_disabled_owner_cleanup_wait_for_ack_before_releasing_reservations() {
    let Some(pool) = shared_pool() else { return };
    let mut conn = pool.get().unwrap();
    let user = insert_user(&mut conn, "shared-cleanup");
    let host = create_host(
        &mut conn,
        HostOwner::User { id: user.id },
        HostAudience::Private,
    );
    let enrollment = machine::issue_enrollment(&mut conn, host, user.id).unwrap();
    machine::redeem_enrollment(&mut conn, &enrollment.code).unwrap();
    machine::record_machine_heartbeat(&mut conn, host, "test-controller", 0).unwrap();
    let owner_close = insert_session(&mut conn, user.id, "shared close");
    let admin_close = insert_session(&mut conn, user.id, "shared banned cleanup");
    let personal = insert_session(&mut conn, user.id, "personal cleanup");
    let stopped = insert_session(&mut conn, user.id, "already stopped shared worker");
    diesel::insert_into(workers::table)
        .values((
            workers::session_id.eq(stopped.id),
            workers::host_id.eq(host),
            workers::phase.eq("stopped"),
            workers::desired_running.eq(false),
        ))
        .execute(&mut conn)
        .unwrap();
    use crate::schema::{scheduled_task_runs as runs, scheduled_tasks as tasks};
    let task = diesel::insert_into(tasks::table)
        .values(crate::models::NewScheduledTask {
            user_id: user.id,
            name: "shared cleanup schedule".into(),
            cron_expression: "0 0 * * *".into(),
            timezone: "UTC".into(),
            hostname: "test kube".into(),
            working_directory: "/workspace".into(),
            prompt: "fixture".into(),
            claude_args: Default::default(),
            agent_type: "codex".into(),
            max_runtime_minutes: 30,
            session_mode: "fresh".into(),
            worktree_mode: "reuse".into(),
            worktree_branch: None,
            session_name: None,
        })
        .returning(tasks::id)
        .get_result::<Uuid>(&mut conn)
        .unwrap();
    let run = Uuid::new_v4();
    diesel::insert_into(runs::table)
        .values((
            runs::id.eq(run),
            runs::task_id.eq(task),
            runs::user_id.eq(user.id),
            runs::session_id.eq(owner_close.id),
            runs::started_at.eq(Utc::now().naive_utc()),
        ))
        .execute(&mut conn)
        .unwrap();
    let owner_token = assignment(&mut conn, host, &owner_close);
    let admin_token = assignment(&mut conn, host, &admin_close);
    let state = test_app_state(pool.clone());
    let manager = &state.session_manager;
    let (tx, mut rx) = crate::handlers::websocket::conn_channel(2);
    manager.register_session(owner_close.id.into(), tx, rx.cancellation_token());

    // The schema guard also applies when a caller bypasses the normal DELETE
    // handler and triggers the assignment foreign-key cascade directly.
    assert!(diesel::delete(sessions::table.find(owner_close.id))
        .execute(&mut conn)
        .is_err());
    let close = crate::handlers::sessions::close_session(&state, &owner_close)
        .await
        .unwrap();
    use axum::response::IntoResponse;
    assert_eq!(
        close.into_response().status(),
        axum::http::StatusCode::ACCEPTED
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        shared::ServerToProxy::SessionTerminated { .. }
    ));
    assert!(matches!(
        crate::handlers::shared_dispatch::resume(&mut conn, &owner_close, user.id),
        Err(AppError::Conflict("Shared session is closing"))
    ));
    assert_eq!(
        runs::table
            .find(run)
            .select(runs::outcome)
            .first::<Option<String>>(&mut conn)
            .unwrap()
            .as_deref(),
        Some("cancelled")
    );
    let retry =
        crate::handlers::shared_host_deletion::request(&mut conn, manager, owner_close.id, true)
            .unwrap()
            .unwrap();
    assert!(retry.waiting);
    assert!(retry.socket_generation.is_none());

    diesel::update(users::table.find(user.id))
        .set(users::disabled.eq(true))
        .execute(&mut conn)
        .unwrap();
    let (deleted, _, _) =
        crate::handlers::helpers::delete_user_sessions(&mut conn, user.id, manager).unwrap();
    assert_eq!(deleted, 2);
    assert!(
        !diesel::select(diesel::dsl::exists(sessions::table.find(personal.id)))
            .get_result::<bool>(&mut conn)
            .unwrap()
    );
    for (session, token) in [(owner_close.id, owner_token), (admin_close.id, admin_token)] {
        assert_eq!(
            workers::table
                .find(session)
                .select((
                    workers::generation,
                    workers::phase,
                    workers::delete_record_costs
                ))
                .first::<(i64, String, Option<bool>)>(&mut conn)
                .unwrap(),
            (2, "stopping".into(), Some(false))
        );
        assert!(tokens::table
            .find(token)
            .select(tokens::revoked)
            .first::<bool>(&mut conn)
            .unwrap());
    }
    assert_eq!(
        running_users(&mut conn, host).unwrap().get(&user.id),
        Some(&2)
    );
    crate::handlers::shared_host_deletion::finish_ready(&state, host)
        .await
        .unwrap();
    assert_eq!(
        running_users(&mut conn, host).unwrap().get(&user.id),
        Some(&2)
    );
    diesel::update(workers::table.filter(workers::host_id.eq(host)))
        .set(workers::phase.eq("stopped"))
        .execute(&mut conn)
        .unwrap();
    crate::handlers::shared_host_deletion::finish_ready(&state, host)
        .await
        .unwrap();
    crate::handlers::shared_host_deletion::finish_ready(&state, host)
        .await
        .unwrap();
    assert_eq!(
        sessions::table
            .filter(sessions::user_id.eq(user.id))
            .count()
            .get_result::<i64>(&mut conn)
            .unwrap(),
        0
    );
    assert_eq!(
        runs::table
            .find(run)
            .select(runs::outcome)
            .first::<Option<String>>(&mut conn)
            .unwrap()
            .as_deref(),
        Some("cancelled")
    );
    diesel::delete(runs::table.find(run))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(tasks::table.find(task))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(hosts::table.find(host))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(users::table.find(user.id))
        .execute(&mut conn)
        .unwrap();
}

#[test]
fn a_full_old_proxy_queue_does_not_cancel_its_replacement() {
    let manager = SessionManager::new();
    let session = Uuid::new_v4();
    let (tx, rx) = crate::handlers::websocket::conn_channel(1);
    let cancel = rx.cancellation_token();
    let generation = manager.register_session(session.into(), tx.clone(), cancel.clone());
    tx.send(shared::ServerToProxy::Heartbeat).unwrap();
    manager.terminate_shared_proxy(session, generation);
    assert!(cancel.is_cancelled());
    let (replacement, receiver) = crate::handlers::websocket::conn_channel(1);
    let fresh = receiver.cancellation_token();
    manager.register_session(session.into(), replacement, fresh.clone());
    manager.terminate_shared_proxy(session, generation);
    assert!(!fresh.is_cancelled());
}

#[tokio::test]
async fn offline_emergency_recovery_requires_stopped_workers_and_fresh_heartbeat() {
    use axum::{
        body::Body,
        extract::{Path, State},
        http::{header, HeaderMap, Request, StatusCode},
        Json,
    };
    use shared::api::shared_worker::{SharedWorkerPhase, SharedWorkerStatus};
    use std::sync::Arc;
    use tower::ServiceExt;

    let Some(pool) = shared_pool() else { return };
    let mut conn = pool.get().unwrap();
    let owner = insert_user(&mut conn, "shared recovery owner");
    let other = insert_user(&mut conn, "shared recovery manager");
    let host = create_host(
        &mut conn,
        HostOwner::User { id: owner.id },
        HostAudience::Selected,
    );
    diesel::insert_into(grants::table)
        .values((
            grants::host_id.eq(host),
            grants::user_id.eq(other.id),
            grants::role.eq("manager"),
        ))
        .execute(&mut conn)
        .unwrap();
    let first = machine::issue_enrollment(&mut conn, host, owner.id).unwrap();
    let old = machine::redeem_enrollment(&mut conn, &first.code).unwrap();
    machine::record_machine_heartbeat(&mut conn, host, "test-controller", 0).unwrap();
    diesel::update(hosts::table.find(host))
        .set(hosts::draining.eq(true))
        .execute(&mut conn)
        .unwrap();
    let outstanding = machine::issue_enrollment(&mut conn, host, owner.id).unwrap();
    diesel::update(hosts::table.find(host))
        .set((
            hosts::draining.eq(false),
            hosts::last_seen_at.eq(Utc::now() - Duration::minutes(2)),
        ))
        .execute(&mut conn)
        .unwrap();
    assert!(matches!(
        authorize_launch(&mut conn, owner.id, host),
        Err(AppError::Conflict(_))
    ));
    let session = insert_session(&mut conn, owner.id, "recovery workload");
    let token = assignment(&mut conn, host, &session);
    let state = Arc::new(test_app_state(pool.clone()));
    let app = crate::routes::build_router(state.clone()).unwrap();
    let request = |who, action: &str, body: &'static str| {
        let jar = tower_cookies::Cookies::default();
        jar.signed(&state.cookie_key)
            .add(crate::auth::web_session::cookie(who, true));
        let cookie = jar.get(shared::protocol::SESSION_COOKIE_NAME).unwrap();
        Request::builder()
            .method(if action == "drain" { "PUT" } else { "POST" })
            .uri(format!("/api/shared-hosts/{host}/{action}"))
            .header(
                header::COOKIE,
                format!("{}={}", cookie.name(), cookie.value()),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    for (actor, expected) in [
        (other.id, StatusCode::FORBIDDEN),
        (owner.id, StatusCode::NO_CONTENT),
    ] {
        let response = app
            .clone()
            .oneshot(request(actor, "enrollment/revoke", ""))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert!(matches!(
        machine::authenticate_machine(&mut conn, &old.machine_token),
        Err(AppError::Unauthorized)
    ));
    assert!(matches!(
        machine::redeem_enrollment(&mut conn, &outstanding.code),
        Err(AppError::Unauthorized)
    ));
    assert!(tokens::table
        .find(token)
        .select(tokens::revoked)
        .first::<bool>(&mut conn)
        .unwrap());
    let recovery = machine::issue_enrollment(&mut conn, host, owner.id).unwrap();
    let fresh = machine::redeem_enrollment(&mut conn, &recovery.code).unwrap();
    machine::record_machine_heartbeat(&mut conn, host, "test-controller", 0).unwrap();
    assert_eq!(
        running_users(&mut conn, host).unwrap().get(&owner.id),
        Some(&1)
    );
    let undrain = || request(owner.id, "drain", r#"{"draining":false}"#);
    assert_eq!(
        app.clone().oneshot(undrain()).await.unwrap().status(),
        StatusCode::CONFLICT
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", fresh.machine_token).parse().unwrap(),
    );
    crate::handlers::shared_dispatch::status(
        State(state.clone()),
        Path((host, session.id)),
        headers,
        Json(SharedWorkerStatus {
            generation: 2,
            status: SharedWorkerPhase::Stopped,
            reason: None,
            exit_code: None,
        }),
    )
    .await
    .unwrap();
    assert!(running_users(&mut conn, host).unwrap().is_empty());
    assert!(matches!(
        authorize_launch(&mut conn, owner.id, host),
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        app.oneshot(undrain()).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert!(authorize_launch(&mut conn, owner.id, host).is_ok());
    diesel::delete(sessions::table.find(session.id))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(hosts::table.find(host))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(users::table.filter(users::id.eq_any([owner.id, other.id])))
        .execute(&mut conn)
        .unwrap();
}

#[tokio::test]
async fn archive_failure_reports_durable_shared_close_as_accepted() {
    use crate::archive::{ArchiveBackendConfig, ArchiveConfig, ArchiveRuntime};
    use axum::response::IntoResponse;
    use std::sync::Arc;
    let Some(pool) = shared_pool() else { return };
    let mut conn = pool.get().unwrap();
    let owner = insert_user(&mut conn, "shared archive failure");
    let host = create_host(
        &mut conn,
        HostOwner::User { id: owner.id },
        HostAudience::Private,
    );
    let session = insert_session(&mut conn, owner.id, "already stopped shared session");
    diesel::insert_into(workers::table)
        .values((
            workers::session_id.eq(session.id),
            workers::host_id.eq(host),
            workers::phase.eq("stopped"),
            workers::desired_running.eq(false),
        ))
        .execute(&mut conn)
        .unwrap();

    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("archive");
    std::fs::File::create(&root).unwrap();
    let mut state = test_app_state(pool.clone());
    state.archive = Some(Arc::new(
        ArchiveRuntime::new(ArchiveConfig {
            backend: ArchiveBackendConfig::Local { root },
            transcripts: true,
            media: false,
        })
        .unwrap(),
    ));
    let response = crate::handlers::sessions::close_session(&state, &session)
        .await
        .unwrap();
    assert_eq!(
        response.into_response().status(),
        axum::http::StatusCode::ACCEPTED
    );
    assert_eq!(
        workers::table
            .find(session.id)
            .select(workers::delete_record_costs)
            .first::<Option<bool>>(&mut conn)
            .unwrap(),
        Some(true)
    );

    state.archive = None;
    crate::handlers::shared_host_deletion::finish_ready(&state, host)
        .await
        .unwrap();
    assert!(sessions::table
        .find(session.id)
        .select(sessions::id)
        .first::<Uuid>(&mut conn)
        .optional()
        .unwrap()
        .is_none());
    diesel::delete(hosts::table.find(host))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(users::table.find(owner.id))
        .execute(&mut conn)
        .unwrap();
}

#[tokio::test]
async fn only_current_organization_admin_can_accept_an_organization_offer() {
    use crate::schema::shared_host_transfer_offers as offers;
    use axum::{
        body::Body,
        http::{header, Request, StatusCode},
    };
    use shared::api::shared_hosts::{
        AcceptSharedHostTransfer, RunningSessions, TransferSharedHost,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    let Some(pool) = shared_pool() else { return };
    let mut conn = pool.get().unwrap();
    let owner = insert_user(&mut conn, "organization offer owner");
    let recipient = insert_user(&mut conn, "organization offer recipient");
    let org_id = org::table.select(org::id).first::<Uuid>(&mut conn).unwrap();
    diesel::insert_into(org_members::table)
        .values((
            org_members::organization_id.eq(org_id),
            org_members::user_id.eq(recipient.id),
            org_members::role.eq("member"),
        ))
        .execute(&mut conn)
        .unwrap();
    let host = create_host(
        &mut conn,
        HostOwner::User { id: owner.id },
        HostAudience::Private,
    );
    diesel::update(hosts::table.find(host))
        .set(hosts::draining.eq(true))
        .execute(&mut conn)
        .unwrap();

    let state = Arc::new(test_app_state(pool.clone()));
    let app = crate::routes::build_router(state.clone()).unwrap();
    let call = |actor, path: &str, body: Vec<u8>| {
        let jar = tower_cookies::Cookies::default();
        jar.signed(&state.cookie_key)
            .add(crate::auth::web_session::cookie(actor, true));
        let cookie = jar.get(shared::protocol::SESSION_COOKIE_NAME).unwrap();
        let request = Request::post(format!("/api/shared-hosts/{host}/{path}"))
            .header(
                header::COOKIE,
                format!("{}={}", cookie.name(), cookie.value()),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        app.clone().oneshot(request)
    };
    let offer = serde_json::to_vec(&TransferSharedHost {
        to: HostOwner::Organization { id: org_id },
        on_revoke: RunningSessions::KeepRunning,
    })
    .unwrap();
    assert_eq!(
        call(owner.id, "transfer", offer).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    let offer_id = offers::table
        .find(host)
        .select(offers::offer_id)
        .first::<Uuid>(&mut conn)
        .unwrap();
    let acceptance = serde_json::to_vec(&AcceptSharedHostTransfer { offer_id }).unwrap();
    assert_eq!(
        call(recipient.id, "transfer/accept", acceptance.clone())
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        locked_host(&mut conn, host).unwrap().owner().unwrap(),
        HostOwner::User { id: owner.id }
    );
    diesel::update(org_members::table.find((org_id, recipient.id)))
        .set(org_members::role.eq("admin"))
        .execute(&mut conn)
        .unwrap();
    assert_eq!(
        call(recipient.id, "transfer/accept", acceptance.clone())
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(recipient.id, "transfer/accept", acceptance)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        locked_host(&mut conn, host).unwrap().owner().unwrap(),
        HostOwner::Organization { id: org_id }
    );
    assert!(machine::issue_enrollment(&mut conn, host, owner.id).is_err());
    assert!(machine::issue_enrollment(&mut conn, host, recipient.id).is_ok());
    diesel::delete(hosts::table.find(host))
        .execute(&mut conn)
        .unwrap();
    diesel::delete(users::table.filter(users::id.eq_any([owner.id, recipient.id])))
        .execute(&mut conn)
        .unwrap();
}
