//! Index 01 inbound webhook. Receipts pin the first target before asynchronous
//! transcription. Marking a receipt complete and staging its session input are
//! one transaction; retries after a lost response cannot start another turn.
mod config;
mod delivery;
mod protocol;

use crate::{
    auth::BrowserUserId,
    errors::AppError,
    schema::{pebble_deliveries as receipts, pebble_webhooks as hooks},
    AppState,
};
use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::{header, StatusCode},
    Json,
};
use chrono::{DateTime, TimeDelta, Utc};
pub use config::{get, rotate, update};
use config::{signing_secret, Webhook};
use diesel::prelude::*;
use protocol::{parse, SignedEvent};
use std::sync::Arc;
use uuid::Uuid;

pub(super) fn require_target(
    conn: &mut PgConnection,
    user: Uuid,
    target: Uuid,
) -> Result<(), AppError> {
    use crate::schema::{sessions, shared_host_sessions};
    let unavailable = AppError::Conflict("Choose another session in Pebble settings");
    if !super::session_access::lock_input_mutator(conn, target, user)? {
        return Err(unavailable);
    }
    let eligible = diesel::select(diesel::dsl::exists(
        sessions::table
            .find(target)
            .filter(sessions::status.ne("replaced"))
            .filter(sessions::scheduled_task_id.is_null()),
    ))
    .get_result::<bool>(conn)?;
    let closing = diesel::select(diesel::dsl::exists(
        shared_host_sessions::table
            .find(target)
            .filter(shared_host_sessions::delete_record_costs.is_not_null()),
    ))
    .get_result::<bool>(conn)?;
    if !eligible || closing {
        return Err(unavailable);
    }
    Ok(())
}

fn credential(row: &Webhook) -> Result<Uuid, AppError> {
    row.signing_nonce
        .filter(|_| row.enabled)
        .ok_or(AppError::NotFound("Pebble webhook"))
}

fn lock_hook(conn: &mut PgConnection, id: Uuid, nonce: Uuid) -> Result<Webhook, AppError> {
    let hook = hooks::table
        .find(id)
        .select(Webhook::as_select())
        .for_update()
        .first::<Webhook>(conn)
        .optional()?
        .ok_or(AppError::NotFound("Pebble webhook"))?;
    if credential(&hook)? != nonce {
        return Err(AppError::Unauthorized);
    }
    Ok(hook)
}

struct Claim {
    user: Uuid,
    target: Option<Uuid>,
    attempt: Uuid,
}

enum Reservation {
    Complete,
    Claimed(Claim),
}

fn reserve(
    conn: &mut PgConnection,
    id: Uuid,
    nonce: Uuid,
    event: &SignedEvent,
    recorded_at: i64,
) -> Result<Reservation, AppError> {
    let hook = lock_hook(conn, id, nonce)?;
    if event.test {
        diesel::update(hooks::table.find(id))
            .set(hooks::last_test_at.eq(diesel::dsl::now))
            .execute(conn)?;
        return Ok(Reservation::Complete);
    }
    let now = Utc::now();
    let attempt = Uuid::new_v4();
    let key = (id, &event.delivery);
    let inserted = diesel::insert_into(receipts::table)
        .values((
            receipts::webhook_id.eq(id),
            receipts::delivery_id.eq(&event.delivery),
            receipts::recorded_at.eq(recorded_at),
            receipts::target_session_id.eq(hook.target_session_id),
            receipts::attempt.eq(attempt),
            receipts::claimed_at.eq(now),
        ))
        .on_conflict_do_nothing()
        .execute(conn)?;
    let target = if inserted == 1 {
        hook.target_session_id
    } else {
        let (target, finished, active, claimed): (
            Option<Uuid>,
            Option<DateTime<Utc>>,
            Option<Uuid>,
            DateTime<Utc>,
        ) = receipts::table
            .find(key)
            .select((
                receipts::target_session_id,
                receipts::finished_at,
                receipts::attempt,
                receipts::claimed_at,
            ))
            .for_update()
            .first(conn)?;
        if finished.is_some() {
            return Ok(Reservation::Complete);
        }
        if active.is_some() && claimed + TimeDelta::minutes(3) > now {
            return Err(AppError::ServiceUnavailable("Pebble delivery in progress"));
        }
        diesel::update(receipts::table.find(key))
            .set((receipts::attempt.eq(attempt), receipts::claimed_at.eq(now)))
            .execute(conn)?;
        target
    };
    Ok(Reservation::Claimed(Claim {
        user: hook.user_id,
        target,
        attempt,
    }))
}

/// Read only the required signed headers and a known endpoint before accepting
/// a bounded request body. The raw bytes, including multipart delimiters, are
/// authenticated before any provider requests or durable writes.
pub async fn receive(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    req: Request,
) -> Result<StatusCode, AppError> {
    let event = SignedEvent::headers(req.headers(), Utc::now().timestamp())?;
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or(AppError::BadRequest("Missing multipart content type"))?
        .to_owned();
    let hook = state
        .with_db(move |conn| {
            hooks::table
                .find(id)
                .select(Webhook::as_select())
                .first::<Webhook>(conn)
                .optional()?
                .ok_or(AppError::NotFound("Pebble webhook"))
        })
        .await?;
    let nonce = credential(&hook)?;
    let cap = usize::try_from(u64::from(state.max_audio_mb) * 1024 * 1024).unwrap_or(usize::MAX);
    let body = to_bytes(req.into_body(), cap.saturating_add(128 * 1024))
        .await
        .map_err(|_| {
            AppError::PayloadTooLarge("Pebble webhook body is too large or incomplete".into())
        })?;
    event.verify(&signing_secret(&state, id, nonce)?, &body)?;
    let parsed = parse(body, &content_type, event.test, cap).await?;
    let delivery_id = event.delivery.clone();
    let reservation = state
        .with_db(move |conn| {
            conn.transaction(|conn| reserve(conn, id, nonce, &event, parsed.recorded_at))
        })
        .await?;
    let Reservation::Claimed(claim) = reservation else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let result = deliver(&state, id, nonce, &claim, &delivery_id, parsed).await;
    if let Err(error) = &result {
        let reason = match error {
            AppError::Conflict(msg)
            | AppError::BadRequest(msg)
            | AppError::ServiceUnavailable(msg) => *msg,
            AppError::Forbidden | AppError::NotFound(_) => {
                "Choose another session in Pebble settings"
            }
            _ => "Voice note delivery failed",
        };
        let attempt = claim.attempt;
        state
            .with_db(move |conn| {
                conn.transaction(|conn| {
                    // Same lock order as acceptance; a superseded attempt cannot
                    // publish a failure or drop the current processor's lease.
                    match lock_hook(conn, id, nonce) {
                        Ok(_) => {}
                        Err(AppError::NotFound(_) | AppError::Unauthorized) => return Ok(()),
                        Err(error) => return Err(error),
                    }
                    let changed = diesel::update(
                        receipts::table
                            .find((id, delivery_id))
                            .filter(receipts::attempt.eq(attempt)),
                    )
                    .set(receipts::attempt.eq(None::<Uuid>))
                    .execute(conn)?;
                    if changed > 0 {
                        diesel::update(hooks::table.find(id))
                            .set(hooks::last_error.eq(reason))
                            .execute(conn)?;
                    }
                    Ok(())
                })
            })
            .await?;
    }
    result.map(|()| StatusCode::NO_CONTENT)
}

async fn deliver(
    state: &Arc<AppState>,
    id: Uuid,
    nonce: Uuid,
    claim: &Claim,
    delivery_id: &str,
    recording: protocol::Recording,
) -> Result<(), AppError> {
    let target = claim.target.ok_or(AppError::Conflict(
        "Choose another session in Pebble settings",
    ))?;
    let user = claim.user;
    let prepared =
        delivery::prepare(state, user, target, recording.transcript, recording.audio).await?;
    let manager = Arc::clone(state);
    let delivery_id = delivery_id.to_owned();
    let attempt = claim.attempt;
    state
        .with_db(move |conn| {
            let staged = conn.transaction::<_, AppError, _>(|conn| {
                lock_hook(conn, id, nonce)?;
                let changed = diesel::update(
                    receipts::table
                        .find((id, delivery_id))
                        .filter(receipts::attempt.eq(attempt)),
                )
                .set((
                    receipts::attempt.eq(None::<Uuid>),
                    receipts::finished_at.eq(diesel::dsl::now),
                ))
                .execute(conn)?;
                if changed == 0 {
                    return Err(AppError::ServiceUnavailable("Pebble delivery superseded"));
                }
                let staged = delivery::stage(&manager, conn, user, target, prepared)?;
                diesel::update(hooks::table.find(id))
                    .set((
                        hooks::last_delivery_at.eq(diesel::dsl::now),
                        hooks::last_error.eq(None::<String>),
                    ))
                    .execute(conn)?;
                Ok(staged)
            })?;
            // Keep publication with the blocking commit even if the phone
            // disconnects while the transaction is completing.
            delivery::publish(&manager, staged);
            Ok(())
        })
        .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_support::{insert_session, insert_user, shared_pool};
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn abandoned_receipt_reclaims_only_its_first_target() {
        let Some(pool) = shared_pool() else {
            return;
        };
        pool.get()
            .unwrap()
            .test_transaction::<_, AppError, _>(|conn| {
                let user = insert_user(conn, "pebble-retry");
                let first = insert_session(conn, user.id, "first");
                let second = insert_session(conn, user.id, "second");
                let id = Uuid::new_v4();
                let nonce = Uuid::new_v4();
                diesel::insert_into(hooks::table)
                    .values((
                        hooks::id.eq(id),
                        hooks::user_id.eq(user.id),
                        hooks::target_session_id.eq(first.id),
                        hooks::enabled.eq(true),
                        hooks::signing_nonce.eq(nonce),
                    ))
                    .execute(conn)?;
                let mut headers = HeaderMap::new();
                for (k, v) in [
                    ("x-index-webhook-version", "1"),
                    ("x-index-timestamp", "105"),
                    ("x-index-trigger", "single-click-hold"),
                    ("x-index-delivery", "pinned"),
                ] {
                    headers.insert(k, HeaderValue::from_static(v));
                }
                headers.insert(
                    "x-index-signature",
                    HeaderValue::from_static(
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    ),
                );
                let event = SignedEvent::headers(&headers, 105)?;
                let Reservation::Claimed(a) = reserve(conn, id, nonce, &event, 105)? else {
                    panic!("first attempt must claim")
                };
                diesel::update(hooks::table.find(id))
                    .set(hooks::target_session_id.eq(second.id))
                    .execute(conn)?;
                assert!(matches!(
                    reserve(conn, id, nonce, &event, 105),
                    Err(AppError::ServiceUnavailable(_))
                ));
                diesel::update(receipts::table.find((id, "pinned")))
                    .set(receipts::claimed_at.eq(Utc::now() - TimeDelta::minutes(4)))
                    .execute(conn)?;
                let Reservation::Claimed(b) = reserve(conn, id, nonce, &event, 105)? else {
                    panic!("expired lease must be reclaimed")
                };
                assert_eq!(b.target, Some(first.id));
                assert_ne!(a.attempt, b.attempt);
                Ok(())
            });
    }
}
