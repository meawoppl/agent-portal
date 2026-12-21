//! Transcript markers point to server-owned decisions. The browser owner chooses the task.
use super::*;
use crate::auth::BrowserUserId;
use crate::schema::{
    schedule_access_requests as requests, schedule_session_grants as grants, sessions,
};
use axum::http::HeaderMap;
use shared::api::{ScheduleAccess, SchedulePermissionCard};

pub async fn request(
    State(state): State<Arc<AppState>>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    Json(access): Json<ScheduleAccess>,
) -> Result<Json<Uuid>, AppError> {
    if access == ScheduleAccess::None {
        return Err(AppError::BadRequest("Choose view or edit access"));
    }
    let auth = state.clone();
    let (id, message) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                let owner = super::agent_access::session_owner(&auth, conn, &headers, session)?;
                let agent_type = sessions::table
                    .find(session)
                    .select(sessions::agent_type)
                    .for_update()
                    .first::<String>(conn)?;
                let edit = access == ScheduleAccess::Edit;
                let now = Utc::now().naive_utc();
                if let Some(id) = requests::table
                    .filter(requests::session_id.eq(session))
                    .filter(requests::can_edit.eq(edit))
                    .filter(requests::approved.is_null())
                    .filter(requests::expires_at.gt(now))
                    .select(requests::id)
                    .first::<Uuid>(conn)
                    .optional()?
                {
                    return Ok((id, None));
                }
                let id = Uuid::new_v4();
                diesel::insert_into(requests::table)
                    .values((
                        requests::id.eq(id),
                        requests::session_id.eq(session),
                        requests::can_edit.eq(edit),
                        requests::expires_at.eq(now + Duration::minutes(10)),
                    ))
                    .execute(conn)?;
                let marker = shared::PortalMessage::with_content(vec![
                    shared::PortalContent::ScheduleAccessRequest { request_id: id },
                ]);
                let message = crate::secrets::redaction::insert_message(
                    conn,
                    crate::models::NewMessage {
                        session_id: session,
                        role: shared::MessageRole::Portal.to_string(),
                        content: marker.to_json().to_string(),
                        user_id: owner,
                        agent_type,
                        provenance_kind: None,
                        provenance_session_id: None,
                        provenance_agent_type: None,
                    },
                )?;
                Ok((id, Some(message)))
            })
        })
        .await?;
    crate::handlers::secrets::publish_approval_notice(&state, message)?;
    Ok(Json(id))
}

fn review(
    conn: &mut PgConnection,
    owner: Uuid,
    session: Uuid,
    id: Uuid,
    decision: Option<Option<Uuid>>,
) -> Result<SchedulePermissionCard, AppError> {
    let (edit, approved, expires) = requests::table
        .inner_join(sessions::table)
        .filter(sessions::user_id.eq(owner))
        .filter(requests::session_id.eq(session))
        .filter(requests::id.eq(id))
        .select((requests::can_edit, requests::approved, requests::expires_at))
        .for_update()
        .first::<(bool, Option<bool>, NaiveDateTime)>(conn)
        .optional()?
        .ok_or(AppError::NotFound("permission request"))?;
    let mut status = match approved {
        Some(true) => "Approved",
        Some(false) => "Denied",
        None if expires <= Utc::now().naive_utc() => "Expired",
        None => "Pending",
    };
    if let Some(task) = decision {
        if status != "Pending" {
            return Err(AppError::Conflict("This request is already closed"));
        }
        if let Some(task) = task {
            scheduled_tasks::table
                .find(task)
                .filter(scheduled_tasks::user_id.eq(owner))
                .select(scheduled_tasks::id)
                .first::<Uuid>(conn)
                .optional()?
                .ok_or(AppError::NotFound("scheduled task"))?;
            diesel::insert_into(grants::table)
                .values((
                    grants::task_id.eq(task),
                    grants::session_id.eq(session),
                    grants::can_edit.eq(edit),
                ))
                .on_conflict((grants::task_id, grants::session_id))
                .do_update()
                .set(
                    grants::can_edit
                        .eq(grants::can_edit.or(diesel::upsert::excluded(grants::can_edit))),
                )
                .execute(conn)?;
        }
        diesel::update(requests::table.find(id))
            .set(requests::approved.eq(task.is_some()))
            .execute(conn)?;
        status = if task.is_some() { "Approved" } else { "Denied" };
    }
    Ok(SchedulePermissionCard {
        access: if edit {
            ScheduleAccess::Edit
        } else {
            ScheduleAccess::View
        },
        status: status.into(),
    })
}

pub async fn inspect(
    State(state): State<Arc<AppState>>,
    BrowserUserId(owner): BrowserUserId,
    Path((session, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<SchedulePermissionCard>, AppError> {
    state
        .with_db(move |conn| review(conn, owner, session, id, None).map(Json))
        .await
}
pub async fn decide(
    State(state): State<Arc<AppState>>,
    BrowserUserId(owner): BrowserUserId,
    Path((session, id)): Path<(Uuid, Uuid)>,
    Json(task): Json<Option<Uuid>>,
) -> Result<Json<SchedulePermissionCard>, AppError> {
    state
        .with_db(move |conn| {
            conn.transaction(|conn| review(conn, owner, session, id, Some(task)).map(Json))
        })
        .await
}
