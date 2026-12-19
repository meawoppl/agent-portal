//! The push dispatcher task (mobile-apps plan §8.2 delivery policy).
//!
//! One long-lived tokio task drains the notification channel and, for each
//! [`NotificationEvent`]:
//!
//! 1. resolves the recipient (the session's owning user) and a display name;
//! 2. respects session muting and recent visible-conversation heartbeats;
//! 3. filters on the user's notification preferences;
//! 4. loads the user's non-disabled subscriptions and claims disconnect alerts
//!    only for interrupted work which has not already notified;
//! 5. delivers to each subscription via the
//!    [`PushTransport`], updating `last_success_at` / `disabled_at` and logging
//!    real failures under the stable `PUSH_DISPATCH_FAILED` marker.

use std::sync::Arc;

use diesel::prelude::*;
use shared::api::NotificationPrefs;
use tokio::sync::mpsc::Receiver;
use tracing::{debug, error};
use uuid::Uuid;

use crate::db::DbConnection;
use crate::markers::PUSH_DISPATCH_FAILED;
use crate::models::PushSubscription;
use crate::push::transport::{PushTransport, SendOutcome};
use crate::push::{ConfiguredTransport, NotificationEvent};
use crate::AppState;

#[cfg(test)]
#[path = "disconnect_tests.rs"]
mod disconnect_tests;

/// Spawn the dispatcher task. Consumes the receiver end of the notification
/// channel; runs until the channel closes (backend shutdown).
pub fn spawn_dispatcher(
    app_state: Arc<AppState>,
    mut rx: Receiver<NotificationEvent>,
    transport: Arc<ConfiguredTransport>,
) {
    tokio::spawn(async move {
        tracing::info!("push dispatcher started");
        while let Some(event) = rx.recv().await {
            let session_id = event.session_id();
            if tokio::time::timeout(
                super::PUSH_EVENT_TIMEOUT,
                dispatch_one(&app_state, transport.as_ref(), event),
            )
            .await
            .is_err()
            {
                error!("{PUSH_DISPATCH_FAILED}: push event timed out for session {session_id}");
            }
        }
        tracing::warn!("push notification channel closed; dispatcher exiting");
    });
}

/// Apply the §8.2 delivery policy to a single event. Never propagates errors —
/// a push is best-effort and must never wedge the dispatcher.
async fn dispatch_one<T: PushTransport>(
    app_state: &AppState,
    transport: &T,
    event: NotificationEvent,
) {
    let session_id = event.session_id();

    let mut conn = match app_state.db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            error!("{PUSH_DISPATCH_FAILED}: no DB connection resolving push recipient: {e}");
            return;
        }
    };

    // (a) Resolve recipient + name in one query. A missing row (session
    // deleted between emit and dispatch) means we can't route — skip.
    let resolved = match resolve_recipient(&mut conn, session_id) {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            debug!("push skipped: session {session_id} has no row (deleted?)");
            return;
        }
        Err(e) => {
            error!("{PUSH_DISPATCH_FAILED}: recipient lookup failed for {session_id}: {e}");
            return;
        }
    };
    let (user_id, db_name, prefs) = resolved;

    // A connected socket is not evidence of attention. Only a short-lived
    // heartbeat from a device in active use can suppress a push.
    match crate::handlers::attention::push_suppressed(
        &mut conn,
        user_id,
        session_id,
        prefs.always_notify,
    ) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => error!("{PUSH_DISPATCH_FAILED}: attention lookup failed: {e}"),
    }

    // (c) Prefs filter, on the user's stored prefs (C6 storage, loaded in the
    // same query as the recipient above).
    if !event.is_enabled(&prefs) {
        debug!(
            "push suppressed for user {user_id}: event kind {} disabled by prefs",
            event.event_kind()
        );
        return;
    }

    // Prefer the name the hook supplied (freshest at the source); fall back to
    // the DB name when the hook didn't have it cheaply.
    let name = if event.session_name().is_empty() {
        db_name
    } else {
        event.session_name().to_string()
    };
    // (d) Fan out to every non-disabled subscription for the user.
    let subs: Vec<PushSubscription> = match crate::schema::push_subscriptions::table
        .filter(crate::schema::push_subscriptions::user_id.eq(user_id))
        .filter(crate::schema::push_subscriptions::disabled_at.is_null())
        .load::<PushSubscription>(&mut conn)
    {
        Ok(subs) => subs,
        Err(e) => {
            error!("{PUSH_DISPATCH_FAILED}: loading subscriptions for {user_id} failed: {e}");
            return;
        }
    };

    if subs.is_empty() {
        debug!("push: user {user_id} has no active subscriptions for session {session_id}");
        return;
    }

    if matches!(event, NotificationEvent::SessionDisconnected { .. }) {
        match super::disconnect::claim_disconnect(&mut conn, session_id) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                error!("{PUSH_DISPATCH_FAILED}: disconnect claim failed for {session_id}: {e:?}");
                return;
            }
        }
    }
    let payload = event.into_payload(name, prefs.content_detail);
    drop(conn);

    for sub in &subs {
        let result =
            deliver_with_deadline(transport, sub, &payload, super::PUSH_DELIVERY_TIMEOUT).await;
        match result {
            Ok(SendOutcome::Delivered) => {
                if let Err(e) = app_state
                    .conn()
                    .and_then(|mut conn| record_success(&mut conn, sub.id).map_err(Into::into))
                {
                    error!(
                        "{PUSH_DISPATCH_FAILED}: recording success for {} failed: {e:?}",
                        sub.id
                    );
                }
            }
            Ok(SendOutcome::GoneDeadEndpoint) => {
                debug!("push endpoint {} gone; disabling subscription", sub.id);
                if let Err(e) = app_state.conn().and_then(|mut conn| {
                    disable_subscription(&mut conn, sub.id).map_err(Into::into)
                }) {
                    error!(
                        "{PUSH_DISPATCH_FAILED}: disabling dead endpoint {} failed: {e:?}",
                        sub.id
                    );
                }
            }
            Err(e) => {
                error!("{PUSH_DISPATCH_FAILED}: delivery to {} failed: {e}", sub.id);
            }
        }
    }
}

async fn deliver_with_deadline<T: PushTransport>(
    transport: &T,
    sub: &PushSubscription,
    payload: &super::PushPayload,
    deadline: std::time::Duration,
) -> Result<SendOutcome, super::transport::PushError> {
    tokio::time::timeout(deadline, transport.send(sub, payload))
        .await
        .unwrap_or_else(|_| {
            Err(super::transport::PushError::Transport(
                "push delivery timed out".into(),
            ))
        })
}

/// Resolve `(owning user, session name, notification prefs)` for a session in
/// one round trip, or `None` when the session row is gone. Prefs semantics
/// match the C6 endpoints: a NULL `users.notification_prefs` column or a
/// stored value that no longer parses both fall back to
/// [`NotificationPrefs::default`].
fn resolve_recipient(
    conn: &mut DbConnection,
    session_id: Uuid,
) -> QueryResult<Option<(Uuid, String, NotificationPrefs)>> {
    use crate::schema::{sessions, users};
    let row = sessions::table
        .inner_join(users::table.on(users::id.eq(sessions::user_id)))
        .filter(sessions::id.eq(session_id))
        .select((
            sessions::user_id,
            sessions::session_name,
            users::notification_prefs,
        ))
        .first::<(
            Uuid,
            String,
            Option<crate::db::jsonb::NotificationPrefsJson>,
        )>(conn)
        .optional()?;
    Ok(row.map(|(user_id, name, stored)| {
        let prefs = stored.map(|v| v.0).unwrap_or_default();
        (user_id, name, prefs)
    }))
}

/// Stamp `last_success_at = now()` after a delivered push.
pub(crate) fn record_success(conn: &mut DbConnection, sub_id: Uuid) -> QueryResult<usize> {
    use crate::schema::push_subscriptions;
    diesel::update(push_subscriptions::table.find(sub_id))
        .set(push_subscriptions::last_success_at.eq(chrono::Utc::now()))
        .execute(conn)
}

/// Mark a subscription's endpoint dead (`disabled_at = now()`) so future
/// dispatches skip it until a re-registration clears the timestamp.
pub(crate) fn disable_subscription(conn: &mut DbConnection, sub_id: Uuid) -> QueryResult<usize> {
    use crate::schema::push_subscriptions;
    diesel::update(push_subscriptions::table.find(sub_id))
        .set(push_subscriptions::disabled_at.eq(chrono::Utc::now()))
        .execute(conn)
}

// DB-touching tests for the dead-endpoint / success bookkeeping. Auto-skip when
// `DATABASE_URL` is unset (so CI without a DB stays green), mirroring the
// pattern in `handlers::messages::db_tests`. Run locally via:
//   DATABASE_URL=postgresql://claude_portal:dev_password_change_in_production@localhost:5432/claude_portal \
//     cargo test -p backend push::dispatcher::db_tests
#[cfg(test)]
mod db_tests {
    use super::*;
    use crate::models::{NewPushSubscription, PushSubscription};

    pub(super) fn make_sub(conn: &mut DbConnection, user_id: Uuid) -> PushSubscription {
        use crate::schema::push_subscriptions;
        let new_sub = NewPushSubscription {
            user_id,
            platform: "webpush".to_string(),
            endpoint_or_token: format!("https://example.invalid/{}", Uuid::new_v4()),
            p256dh: Some("p256dh".to_string()),
            auth: Some("auth".to_string()),
            device_label: Some("test".to_string()),
        };
        diesel::insert_into(push_subscriptions::table)
            .values(&new_sub)
            .get_result::<PushSubscription>(conn)
            .expect("insert test subscription")
    }

    #[test]
    fn dead_endpoint_sets_disabled_at() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("db conn");
        let user = crate::test_support::insert_user(&mut conn, "push");
        let sub = make_sub(&mut conn, user.id);
        assert!(sub.disabled_at.is_none());

        let n = disable_subscription(&mut conn, sub.id).expect("disable");
        assert_eq!(n, 1);

        use crate::schema::push_subscriptions;
        let reloaded: PushSubscription = push_subscriptions::table
            .find(sub.id)
            .first(&mut conn)
            .expect("reload");
        assert!(reloaded.disabled_at.is_some(), "disabled_at should be set");

        // A disabled endpoint drops out of the dispatch fan-out query.
        let active: Vec<PushSubscription> = push_subscriptions::table
            .filter(push_subscriptions::user_id.eq(user.id))
            .filter(push_subscriptions::disabled_at.is_null())
            .load(&mut conn)
            .expect("load active");
        assert!(active.iter().all(|s| s.id != sub.id));
    }

    #[test]
    fn record_success_sets_last_success_at() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("db conn");
        let user = crate::test_support::insert_user(&mut conn, "push");
        let sub = make_sub(&mut conn, user.id);
        assert!(sub.last_success_at.is_none());

        let n = record_success(&mut conn, sub.id).expect("record success");
        assert_eq!(n, 1);

        use crate::schema::push_subscriptions;
        let reloaded: PushSubscription = push_subscriptions::table
            .find(sub.id)
            .first(&mut conn)
            .expect("reload");
        assert!(reloaded.last_success_at.is_some());
    }

    #[test]
    fn resolve_recipient_finds_owner_and_name() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("db conn");
        let user = crate::test_support::insert_user(&mut conn, "push");

        let session = crate::test_support::insert_session(&mut conn, user.id, "resolve-test");
        let session_id = session.id;

        let resolved = resolve_recipient(&mut conn, session_id).expect("resolve");
        // A fresh user has NULL notification_prefs -> defaults (C6 semantics).
        assert_eq!(
            resolved,
            Some((
                user.id,
                "resolve-test".to_string(),
                NotificationPrefs::default()
            ))
        );

        // Unknown session resolves to None.
        assert_eq!(
            resolve_recipient(&mut conn, Uuid::new_v4()).expect("resolve missing"),
            None
        );
    }
    #[tokio::test]
    async fn connected_desktop_does_not_suppress_phone_but_viewing_and_mute_do() {
        struct Delivery(std::sync::atomic::AtomicUsize);
        impl crate::push::PushTransport for Delivery {
            async fn send(
                &self,
                _: &PushSubscription,
                _: &crate::push::PushPayload,
            ) -> Result<SendOutcome, crate::push::PushError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(SendOutcome::Delivered)
            }
        }
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "push-attention");
        let session = crate::test_support::insert_session(&mut conn, user.id, "attention");
        make_sub(&mut conn, user.id);
        let state = crate::test_support::test_app_state(pool);
        let (tx, _rx) = crate::handlers::websocket::conn_channel(16);
        state.session_manager.add_user_client(user.id, tx);
        let event = crate::push::NotificationEvent::TurnComplete {
            session_id: session.id,
            session_name: String::new(),
        };
        let transport = Delivery(std::sync::atomic::AtomicUsize::new(0));
        dispatch_one(&state, &transport, event.clone()).await;
        assert_eq!(
            transport.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an unattended connected desktop must not silence the phone"
        );
        let mut request = shared::api::UpdateSessionAttention {
            client_id: Uuid::new_v4(),
            viewing: true,
            seen_reply_id: None,
            muted: None,
        };
        crate::handlers::attention::update_receipt(&mut conn, user.id, session.id, &request)
            .unwrap();
        dispatch_one(&state, &transport, event.clone()).await;
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        request.viewing = false;
        request.muted = Some(true);
        crate::handlers::attention::update_receipt(&mut conn, user.id, session.id, &request)
            .unwrap();
        dispatch_one(&state, &transport, event).await;
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Stuck;
    impl PushTransport for Stuck {
        async fn send(
            &self,
            _: &PushSubscription,
            _: &super::super::PushPayload,
        ) -> Result<SendOutcome, super::super::transport::PushError> {
            std::future::pending().await
        }
    }
    #[tokio::test]
    async fn stuck_transport_times_out_and_next_delivery_can_proceed() {
        let sub = PushSubscription {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            platform: "webpush".into(),
            endpoint_or_token: "unused".into(),
            p256dh: None,
            auth: None,
            device_label: None,
            created_at: chrono::Utc::now(),
            last_success_at: None,
            disabled_at: None,
        };
        let payload = super::super::NotificationEvent::TurnComplete {
            session_id: Uuid::new_v4(),
            session_name: "test".into(),
        }
        .into_payload(
            "test".into(),
            shared::api::NotificationContentDetail::Generic,
        );
        let deadline = std::time::Duration::from_millis(5);
        assert!(deliver_with_deadline(&Stuck, &sub, &payload, deadline)
            .await
            .is_err());
        assert_eq!(
            deliver_with_deadline(
                &crate::push::transport::LogTransport,
                &sub,
                &payload,
                deadline
            )
            .await
            .unwrap(),
            SendOutcome::Delivered
        );
    }
}
