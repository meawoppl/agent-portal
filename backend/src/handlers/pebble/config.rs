use super::*;
use axum::response::{IntoResponse, Response};
use chrono::DateTime;
use shared::api::pebble::{PebbleConfig, UpdatePebbleConfig};

#[derive(Queryable, Selectable)]
#[diesel(table_name=hooks)]
pub(super) struct Webhook {
    pub id: Uuid,
    pub user_id: Uuid,
    pub enabled: bool,
    pub target_session_id: Option<Uuid>,
    pub signing_nonce: Option<Uuid>,
    last_test_at: Option<DateTime<Utc>>,
    last_delivery_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

fn view(state: &AppState, row: Option<Webhook>, reveal: bool) -> Result<Response, AppError> {
    let signing_secret = if reveal {
        row.as_ref()
            .and_then(|r| {
                r.signing_nonce
                    .map(|nonce| signing_secret(state, r.id, nonce))
            })
            .transpose()?
    } else {
        None
    };
    let webhook_url = row.as_ref().map(|r| {
        format!(
            "{}/api/webhooks/pebble/{}",
            state.public_url.trim_end_matches('/'),
            r.id
        )
    });
    let config = PebbleConfig {
        enabled: row.as_ref().is_some_and(|r| r.enabled),
        target_session_id: row.as_ref().and_then(|r| r.target_session_id),
        webhook_url,
        last_test_at: row
            .as_ref()
            .and_then(|r| r.last_test_at)
            .map(|d| d.to_rfc3339()),
        last_delivery_at: row
            .as_ref()
            .and_then(|r| r.last_delivery_at)
            .map(|d| d.to_rfc3339()),
        last_error: row.and_then(|r| r.last_error),
        signing_secret,
    };
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(config),
    )
        .into_response())
}

// The database stores only a rotatable nonce. The endpoint-specific signing
// key is derived with a domain separator and cannot be recovered from a DB
// backup alone. Rotating the Portal signing key requires re-pairing the app.
pub(super) fn signing_secret(state: &AppState, id: Uuid, nonce: Uuid) -> Result<String, AppError> {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(state.cookie_key.signing())
        .map_err(|_| AppError::Internal("Cannot initialize webhook signing key".into()))?;
    mac.update(b"agent-portal:pebble:v1\0");
    mac.update(id.as_bytes());
    mac.update(nonce.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub async fn get(
    State(state): State<Arc<AppState>>,
    BrowserUserId(user): BrowserUserId,
) -> Result<Response, AppError> {
    let row = state
        .with_db(move |conn| {
            Ok(hooks::table
                .filter(hooks::user_id.eq(user))
                .select(Webhook::as_select())
                .first(conn)
                .optional()?)
        })
        .await?;
    view(&state, row, false)
}

pub async fn update(
    State(state): State<Arc<AppState>>,
    BrowserUserId(user): BrowserUserId,
    Json(req): Json<UpdatePebbleConfig>,
) -> Result<Response, AppError> {
    if req.enabled && req.target_session_id.is_none() {
        return Err(AppError::BadRequest("Choose a target session"));
    }
    let (row, reveal) = state
        .with_db(move |conn| {
            conn.transaction(|conn| {
                diesel::insert_into(hooks::table)
                    .values((hooks::id.eq(Uuid::new_v4()), hooks::user_id.eq(user)))
                    .on_conflict(hooks::user_id)
                    .do_nothing()
                    .execute(conn)?;
                let old: Webhook = hooks::table
                    .filter(hooks::user_id.eq(user))
                    .select(Webhook::as_select())
                    .for_update()
                    .first(conn)?;
                if let Some(target) = req
                    .target_session_id
                    .filter(|_| req.enabled || old.target_session_id != req.target_session_id)
                {
                    require_target(conn, user, target)?;
                }
                let reveal = req.enabled && old.signing_nonce.is_none();
                let nonce = if reveal {
                    Some(Uuid::new_v4())
                } else {
                    old.signing_nonce
                };
                let row = diesel::update(hooks::table.find(old.id))
                    .set((
                        hooks::enabled.eq(req.enabled),
                        hooks::target_session_id.eq(req.target_session_id),
                        hooks::signing_nonce.eq(nonce),
                    ))
                    .returning(Webhook::as_returning())
                    .get_result(conn)?;
                Ok((row, reveal))
            })
        })
        .await?;
    view(&state, Some(row), reveal)
}

pub async fn rotate(
    State(state): State<Arc<AppState>>,
    BrowserUserId(user): BrowserUserId,
) -> Result<Response, AppError> {
    let row = state
        .with_db(move |conn| {
            diesel::update(
                hooks::table
                    .filter(hooks::user_id.eq(user))
                    .filter(hooks::enabled.eq(true)),
            )
            .set(hooks::signing_nonce.eq(Uuid::new_v4()))
            .returning(Webhook::as_returning())
            .get_result::<Webhook>(conn)
            .optional()?
            .ok_or(AppError::Conflict(
                "Enable the webhook before rotating its signing secret",
            ))
        })
        .await?;
    view(&state, Some(row), true)
}
