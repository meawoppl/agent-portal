//! Session streams on an opted-in browser socket. Every subscription owns its
//! presence, replay cursor, outbound queue, uploads, and stream redaction state.
use super::{
    claude_stream_redaction, frame_session, handle_web_client_message, redact_history,
    replay_history, replay_pending_permission, sanitize_delivery, scoped_rules,
    with_socket_redaction, AppError, AppState, Delivery, PendingUpload, SessionId, SessionManager,
    WebClientCtx, WebClientSender,
};
use crate::handlers::federation::{message_scope, LinkedAuth};
use crate::handlers::websocket::{conn_channel, ConnReceiver, WEB_CLIENT_CHANNEL_CAPACITY};
use axum::extract::ws::Utf8Bytes;
use diesel::prelude::*;
use serde::Serialize;
use serde_json::value::RawValue;
use shared::{api::TokenScope, ClientToServer, ServerToClient};
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::mpsc;
use tokio_util::sync::WaitForCancellationFutureOwned;
use uuid::Uuid;

const MAX_SUBSCRIPTIONS: usize = 64;
const ACCESS_UNAVAILABLE: &str = "Session access unavailable";

type Replay = mpsc::Receiver<std::io::Result<String>>;

struct Subscription {
    session_id: Uuid,
    manager: SessionManager,
    sender: WebClientSender,
    receiver: ConnReceiver<ServerToClient>,
    closed: Pin<Box<WaitForCancellationFutureOwned>>,
    replay: Option<Replay>,
    uploads: HashMap<String, PendingUpload>,
    stream: claude_stream_redaction::Stream,
}

impl Subscription {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<SubscriptionEvent> {
        if self.closed.as_mut().poll(cx).is_ready() {
            return Poll::Ready(SubscriptionEvent::Ended("Session delivery interrupted"));
        }
        if let Some(replay) = &mut self.replay {
            match replay.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(json))) => return Poll::Ready(SubscriptionEvent::Replay(json)),
                Poll::Ready(Some(Err(error))) => {
                    tracing::warn!(%error, session_id = %self.session_id, "Subscription history replay failed");
                    return Poll::Ready(SubscriptionEvent::Ended("History replay interrupted"));
                }
                Poll::Ready(None) => self.replay = None,
            }
        }
        self.receiver.poll_delivery(cx).map(|event| match event {
            Some(frame) => SubscriptionEvent::Live(frame),
            None => SubscriptionEvent::Ended("Session delivery interrupted"),
        })
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.sender.cancel();
        self.manager
            .remove_web_client(&self.session_id, &self.sender);
    }
}

pub(super) enum SubscriptionEvent {
    Replay(String),
    Live(Delivery<ServerToClient>),
    Ended(&'static str),
}

pub(super) enum Outgoing {
    Session { session_id: Uuid, json: Utf8Bytes },
    Control(ServerToClient),
}

#[derive(Default)]
pub(super) struct Subscriptions(VecDeque<(Uuid, Subscription)>);

impl Subscriptions {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) async fn next(&mut self) -> (Uuid, SubscriptionEvent) {
        poll_fn(|cx| {
            for (index, (id, state)) in self.0.iter_mut().enumerate() {
                if let Poll::Ready(event) = state.poll(cx) {
                    let id = *id;
                    self.0.rotate_left(index + 1);
                    return Poll::Ready((id, event));
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Idle subscriptions must also lose access without waiting for a frame.
    pub(super) async fn sweep_revoked(
        &mut self,
        state: &AppState,
        user_id: Uuid,
    ) -> Vec<ServerToClient> {
        use crate::schema::{session_members, users};
        let sessions: Vec<_> = self.0.iter().map(|(_, sub)| sub.session_id).collect();
        let allowed = state
            .with_db(move |conn| {
                session_members::table
                    .inner_join(users::table.on(users::id.eq(session_members::user_id)))
                    .filter(session_members::session_id.eq_any(sessions))
                    .filter(session_members::user_id.eq(user_id))
                    .filter(users::disabled.eq(false))
                    .select(session_members::session_id)
                    .load::<Uuid>(conn)
                    .map_err(Into::into)
            })
            .await;
        // A transient check failure supplies no evidence of revocation.
        // Delivery independently fails closed until a live check succeeds.
        let Ok(allowed) = allowed else {
            return Vec::new();
        };
        let revoked: Vec<_> = self
            .0
            .iter()
            .filter(|(_, sub)| !allowed.contains(&sub.session_id))
            .map(|(id, _)| *id)
            .collect();
        revoked
            .into_iter()
            .map(|id| self.end(id, ACCESS_UNAVAILABLE))
            .collect()
    }

    fn remove(&mut self, subscription_id: Uuid) {
        self.0.retain(|(id, _)| *id != subscription_id);
    }

    pub(super) fn end(&mut self, subscription_id: Uuid, reason: &str) -> ServerToClient {
        self.remove(subscription_id);
        ServerToClient::SubscriptionEnded {
            subscription_id,
            reason: reason.into(),
        }
    }

    pub(super) async fn handle(
        &mut self,
        frame: ClientToServer,
        state: &Arc<AppState>,
        linked: Option<&LinkedAuth>,
        user_id: Uuid,
        browser_consent_until: Option<i64>,
    ) -> Option<ServerToClient> {
        match frame {
            ClientToServer::Subscribe {
                subscription_id,
                session_id,
                replay_after,
                ..
            } => {
                // A retry for an active ID cannot replace its authority or reset its stream.
                if self.0.iter().any(|(id, _)| *id == subscription_id) {
                    return None;
                }
                let error = if self.0.len() >= MAX_SUBSCRIPTIONS {
                    Some("Too many session subscriptions")
                } else {
                    match subscribe(state, linked, user_id, session_id, replay_after).await {
                        Ok(subscription) => {
                            self.0.push_back((subscription_id, subscription));
                            None
                        }
                        Err(_) => Some(ACCESS_UNAVAILABLE),
                    }
                };
                Some(ServerToClient::Subscribed {
                    subscription_id,
                    error: error.map(str::to_owned),
                })
            }
            ClientToServer::Unsubscribe { subscription_id } => {
                self.remove(subscription_id);
                None
            }
            ClientToServer::Session {
                subscription_id,
                message,
            } => {
                let (_, subscription) = self.0.iter_mut().find(|(id, _)| *id == subscription_id)?;
                // Never recursively dispatch a control frame or let a client supply
                // a replacement session ID through the inner envelope.
                match *message {
                    ClientToServer::AgentInput { .. }
                    | ClientToServer::FileUploadStart(_)
                    | ClientToServer::FileUploadChunk(_)
                    | ClientToServer::PermissionResponse(_)
                    | ClientToServer::ManagedPermissionResponse { .. }
                    | ClientToServer::Interrupt
                    | ClientToServer::ScheduleLimitContinuation { .. } => {}
                    _ => return Some(self.end(subscription_id, "Invalid session command")),
                }
                if dispatch(
                    subscription,
                    state,
                    linked,
                    user_id,
                    browser_consent_until,
                    *message,
                )
                .await
                .is_err()
                {
                    return Some(self.end(subscription_id, ACCESS_UNAVAILABLE));
                }
                None
            }
            _ => Some(ServerToClient::Error {
                message: "Session commands need a subscription ID".into(),
            }),
        }
    }

    pub(super) async fn prepare_delivery(
        &mut self,
        id: Uuid,
        event: SubscriptionEvent,
        state: &AppState,
        user_id: Uuid,
    ) -> Outgoing {
        let Some((_, subscription)) = self.0.iter_mut().find(|(key, _)| *key == id) else {
            return Outgoing::Control(self.end(id, "Subscription unavailable"));
        };
        let session_id = subscription.session_id;
        let json = match event {
            SubscriptionEvent::Replay(json) => {
                with_socket_redaction(state, Some(session_id), |checked| {
                    redact_history(scoped_rules(checked, user_id), json).map(Into::into)
                })
                .await
            }
            SubscriptionEvent::Live(frame) => {
                let message = match &frame {
                    Delivery::Owned(message) => message,
                    Delivery::Shared { value, .. } => value.as_ref(),
                };
                if delivery_session(session_id, message) != session_id {
                    return Outgoing::Control(self.end(id, "Subscription delivery interrupted"));
                }
                with_socket_redaction(state, Some(session_id), |checked| {
                    let binding = Some((session_id, checked.owner, checked.catalog.generation));
                    sanitize_delivery(
                        scoped_rules(checked, user_id),
                        frame,
                        &mut subscription.stream,
                        binding,
                    )
                })
                .await
            }
            SubscriptionEvent::Ended(reason) => return Outgoing::Control(self.end(id, reason)),
        };
        match json.and_then(|json| envelope(id, json)) {
            Some(json) => Outgoing::Session { session_id, json },
            None => Outgoing::Control(self.end(id, "Subscription delivery interrupted")),
        }
    }
}

fn delivery_session(session_id: Uuid, frame: &ServerToClient) -> Uuid {
    match frame {
        ServerToClient::EditStackUpdated { session_id, .. }
        | ServerToClient::ForwardsChanged { session_id, .. }
        | ServerToClient::SessionExited { session_id, .. }
        | ServerToClient::SessionProgress { session_id, .. } => *session_id,
        ServerToClient::TurnMetrics(metrics) => metrics.session_id,
        _ => frame_session(Some(session_id), frame).unwrap_or(session_id),
    }
}

/// Embed the already-redacted JSON without re-parsing the potentially large
/// transcript payload or serializing it as a quoted string.
fn envelope(subscription_id: Uuid, json: Utf8Bytes) -> Option<Utf8Bytes> {
    #[derive(Serialize)]
    struct Envelope<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        subscription_id: Uuid,
        message: &'a RawValue,
    }
    let message: &RawValue = serde_json::from_str(json.as_str()).ok()?;
    serde_json::to_string(&Envelope {
        kind: "Session",
        subscription_id,
        message,
    })
    .ok()
    .map(Into::into)
}

pub(super) async fn check_delivery(
    state: &AppState,
    linked: Option<&LinkedAuth>,
    session_id: Uuid,
    user_id: Uuid,
) -> Result<(), AppError> {
    let linked = linked.cloned();
    state
        .with_db(move |conn| {
            verify_access(conn, linked.as_ref(), TokenScope::Read, session_id, user_id)
        })
        .await
}

fn verify_access(
    conn: &mut diesel::PgConnection,
    linked: Option<&LinkedAuth>,
    scope: TokenScope,
    session_id: Uuid,
    user_id: Uuid,
) -> Result<(), AppError> {
    use crate::schema::{session_members, users};
    if let Some(auth) = linked {
        auth.authorize_with_conn(conn, scope)?;
    }
    let allowed = diesel::select(diesel::dsl::exists(
        session_members::table
            .inner_join(users::table.on(users::id.eq(session_members::user_id)))
            .filter(session_members::session_id.eq(session_id))
            .filter(session_members::user_id.eq(user_id))
            .filter(users::disabled.eq(false)),
    ))
    .get_result::<bool>(conn)?;
    if !allowed {
        return Err(AppError::NotFound("Session not found"));
    }
    Ok(())
}

async fn subscribe(
    state: &Arc<AppState>,
    linked: Option<&LinkedAuth>,
    user_id: Uuid,
    session_id: Uuid,
    replay_after: Option<String>,
) -> Result<Subscription, AppError> {
    let app = state.clone();
    let linked = linked.cloned();
    state
        .db_pool
        .run_db_work(move || {
            verify_access(
                &mut *app.conn()?,
                linked.as_ref(),
                TokenScope::Read,
                session_id,
                user_id,
            )?;
            let (sender, receiver) = conn_channel(WEB_CLIENT_CHANNEL_CAPACITY);
            let closed = Box::pin(receiver.cancellation_token().cancelled_owned());
            let manager = app.session_manager.clone();
            // Subscribe to live delivery first so no message can fall in the gap
            // before the replay plan snapshots the database.
            manager.add_web_client_with_progress(session_id, sender.clone());
            let replay = replay_history(
                &app.db_pool,
                session_id,
                replay_after,
                app.message_retention_count,
            );
            replay_pending_permission(
                &manager,
                &SessionId::from(session_id),
                &app.db_pool,
                session_id,
                &sender,
            );
            Ok(Subscription {
                session_id,
                manager,
                sender,
                receiver,
                closed,
                replay: Some(replay),
                uploads: HashMap::new(),
                stream: claude_stream_redaction::Stream::default(),
            })
        })
        .await?
}

async fn dispatch(
    subscription: &mut Subscription,
    state: &Arc<AppState>,
    linked: Option<&LinkedAuth>,
    user_id: Uuid,
    browser_consent_until: Option<i64>,
    frame: ClientToServer,
) -> Result<(), AppError> {
    let session_id = subscription.session_id;
    let app = state.clone();
    let linked = linked.cloned();
    let sender = subscription.sender.clone();
    let cancel = subscription.receiver.cancellation_token();
    let mut uploads = std::mem::take(&mut subscription.uploads);
    subscription.uploads = state
        .db_pool
        .run_db_work(move || {
            if cancel.is_cancelled() {
                return Err(AppError::ServiceUnavailable("Subscription cancelled"));
            }
            verify_access(
                &mut *app.conn()?,
                linked.as_ref(),
                message_scope(&frame),
                session_id,
                user_id,
            )?;
            let ctx = WebClientCtx {
                app_state: &app,
                session_manager: &app.session_manager,
                db_pool: &app.db_pool,
                tx: &sender,
                user_id,
                initial_replay_limit: app.message_retention_count,
                browser_consent_until,
            };
            handle_web_client_message(
                frame,
                ctx,
                &mut Some(SessionId::from(session_id)),
                &mut Some(session_id),
                &mut uploads,
                &mut None,
            );
            Ok::<_, AppError>(uploads)
        })
        .await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_replay_does_not_block_live_frames_from_another_subscription() {
        let manager = SessionManager::new();
        let mut subscriptions = Subscriptions::default();
        let mut replays = Vec::new();
        let ids: Vec<_> = (0..2).map(|_| Uuid::new_v4()).collect();
        for id in ids.iter().copied() {
            let (sender, receiver) = conn_channel(2);
            let closed = Box::pin(receiver.cancellation_token().cancelled_owned());
            let (producer, replay) = mpsc::channel(1);
            replays.push(producer);
            manager.add_web_client(id.into(), sender.clone());
            subscriptions.0.push_back((
                id,
                Subscription {
                    session_id: id,
                    manager: manager.clone(),
                    sender,
                    receiver,
                    closed,
                    replay: Some(replay),
                    uploads: HashMap::new(),
                    stream: claude_stream_redaction::Stream::default(),
                },
            ));
        }
        drop(replays.pop());
        for id in ids.iter().copied() {
            manager
                .broadcast_to_web_clients(&id, ServerToClient::AgentProgress { bars: Vec::new() });
        }

        let (id, event) =
            tokio::time::timeout(std::time::Duration::from_secs(2), subscriptions.next())
                .await
                .unwrap();
        assert_eq!(id, ids[1]);
        assert!(matches!(event, SubscriptionEvent::Live(_)));
        subscriptions.remove(ids[0]);
        assert!(
            replays[0].is_closed(),
            "unsubscribe drops the replay receiver"
        );
    }

    #[test]
    fn addressed_json_round_trips_as_typed_frame() {
        let id = Uuid::new_v4();
        let json = Utf8Bytes::from(r#"{"type":"HistoryBatch","entries":[]}"#);
        let frame: ServerToClient =
            serde_json::from_str(envelope(id, json).unwrap().as_str()).unwrap();
        assert!(
            matches!(frame, ServerToClient::Session { subscription_id, message } if subscription_id == id
            && matches!(*message, ServerToClient::HistoryBatch { .. }))
        );
    }
}
