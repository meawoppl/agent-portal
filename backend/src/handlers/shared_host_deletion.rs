//! Keep shared-worker reservations through acknowledged teardown, including
//! closures hidden by session/account cascades.
use crate::{
    errors::AppError,
    handlers::websocket::SessionManager,
    models::Session,
    schema::{sessions, shared_host_sessions as workers, shared_hosts as hosts, users},
    AppState,
};
use diesel::prelude::*;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub waiting: bool,
    pub record_costs: bool,
    pub socket_generation: Option<u64>,
}

/// Record deletion before stopping the worker so no resume can overtake an
/// archive or deferred delete. Caller commits before notifying the proxy.
pub(super) fn request(
    conn: &mut PgConnection,
    manager: &SessionManager,
    session: Uuid,
    record_costs: bool,
) -> QueryResult<Option<Request>> {
    conn.transaction(|conn| {
        let Some(host) = workers::table
            .find(session)
            .select(workers::host_id)
            .first::<Uuid>(conn)
            .optional()?
        else {
            return Ok(None);
        };
        hosts::table
            .find(host)
            .select(hosts::id)
            .for_update()
            .first::<Uuid>(conn)?;
        let Some((desired, previous)) = workers::table
            .find(session)
            .for_update()
            .select((workers::desired_running, workers::delete_record_costs))
            .first::<(bool, Option<bool>)>(conn)
            .optional()?
        else {
            return Ok(None);
        };
        let socket_generation = desired
            .then(|| manager.current_connection_gen(&session))
            .flatten();
        let record_costs = record_costs && previous.unwrap_or(true);
        diesel::update(workers::table.find(session))
            .set(workers::delete_record_costs.eq(Some(record_costs)))
            .execute(conn)?;
        if desired {
            crate::db::session_lifecycle::pause(conn, session)?;
        }
        let waiting = workers::table
            .find(session)
            .select(workers::phase)
            .first::<String>(conn)?
            == "stopping";
        Ok(Some(Request {
            waiting,
            record_costs,
            socket_generation,
        }))
    })
}

/// A disabled owner can no longer resume or claim. Reconciliation records
/// closure if a request raced the administrator's first roster scan.
pub(super) fn fence_disabled(
    conn: &mut PgConnection,
    manager: &SessionManager,
    host: Uuid,
) -> QueryResult<Vec<(Uuid, u64)>> {
    let ids = workers::table
        .inner_join(sessions::table.inner_join(users::table))
        .filter(workers::host_id.eq(host))
        .filter(users::disabled.eq(true))
        .filter(workers::delete_record_costs.is_null())
        .select(workers::session_id)
        .order(workers::session_id)
        .load::<Uuid>(conn)?;
    let mut sockets = Vec::new();
    for id in ids {
        if let Some(Request {
            socket_generation: Some(generation),
            ..
        }) = request(conn, manager, id, false)?
        {
            sockets.push((id, generation));
        }
    }
    Ok(sockets)
}

/// Complete a bounded batch after the controller confirmed teardown. A failed
/// archive remains queued for the next reconcile rather than losing history.
pub(super) async fn finish_ready(state: &AppState, host: Uuid) -> Result<(), AppError> {
    let rows = state
        .with_db(move |conn| {
            workers::table
                .inner_join(sessions::table)
                .filter(workers::host_id.eq(host))
                .filter(workers::desired_running.eq(false))
                .filter(workers::phase.ne("stopping"))
                .filter(workers::delete_record_costs.is_not_null())
                .select((Session::as_select(), workers::delete_record_costs))
                .order(workers::session_id)
                .limit(8)
                .load::<(Session, Option<bool>)>(conn)
                .map_err(Into::into)
        })
        .await?;
    for (session, record_costs) in rows {
        finish_one(state, &session, record_costs == Some(true)).await;
    }
    Ok(())
}
pub(super) async fn finish_one(state: &AppState, session: &Session, record_costs: bool) -> bool {
    match super::sessions::archive_and_delete(state, session, record_costs, false).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(?error, session_id = %session.id, "{}: shared session deletion will retry", crate::markers::SHARED_HOST_DELETE_FAILED);
            false
        }
    }
}
