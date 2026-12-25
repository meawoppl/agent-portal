//! Session streams carried on each portal's user socket.
//!
//! When a server acknowledges `session-subscriptions.v1`, every mounted
//! `SessionView` of that portal subscribes over the one user socket instead of
//! opening its own, so a dashboard holds one socket per portal rather than one
//! per session it has shown. Against a server that does not, views keep their
//! own socket (`Link::Legacy`).
//!
//! The user socket (`use_client_websocket`) owns the transport and reports its
//! state here. A view asks [`resolve`] which path to use, then [`subscribe`]s
//! under a fresh id. Frames addressed to that id reach only that view. When
//! the user socket drops, every route is told [`RouteEvent::Lost`]; views then
//! reconnect as they would after losing their own socket, subscribing again
//! with a new id and their current replay watermark.

use crate::portal_client::ConnId;
use futures_channel::{mpsc, oneshot};
use futures_util::future::{select, Either};
use shared::{ClientToServer, ServerToClient};
use std::{cell::RefCell, collections::HashMap};
use uuid::Uuid;

/// How long a view waits for its portal's user socket to finish negotiating
/// before using its own socket instead.
const RESOLVE_TIMEOUT_MS: u32 = 20_000;

/// What a subscription's route delivers.
#[derive(Debug)]
pub(crate) enum RouteEvent {
    Subscribed,
    Message(Box<ServerToClient>),
    Ended(String),
    /// The user socket carrying the subscription is gone.
    Lost,
}

#[derive(Clone)]
enum Link {
    /// Negotiating, or reconnecting after a drop.
    Connecting,
    Mux {
        generation: u64,
        sender: mpsc::UnboundedSender<ClientToServer>,
    },
    /// The server does not multiplex, or the user socket gave up.
    Legacy(Option<u64>),
}

#[derive(Default)]
struct Slot {
    link: Option<Link>,
    routes: HashMap<Uuid, mpsc::UnboundedSender<RouteEvent>>,
    waiters: Vec<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Registry {
    generation: u64,
    slots: HashMap<ConnId, Slot>,
}

thread_local! { static REGISTRY: RefCell<Registry> = RefCell::default(); }

fn with_slot<T>(conn: ConnId, f: impl FnOnce(&mut Slot) -> T) -> T {
    REGISTRY.with_borrow_mut(|registry| f(registry.slots.entry(conn).or_default()))
}

fn wake(slot: &mut Slot) {
    for waiter in slot.waiters.drain(..) {
        let _ = waiter.send(());
    }
}

fn lose_routes(slot: &mut Slot) {
    for (_, route) in slot.routes.drain() {
        let _ = route.unbounded_send(RouteEvent::Lost);
    }
}

/// The user socket for `conn` is (re)negotiating.
pub(crate) fn connecting(conn: ConnId) {
    with_slot(conn, |slot| {
        slot.link = Some(Link::Connecting);
        lose_routes(slot);
    });
}

/// The user socket for `conn` negotiated. With `multiplexed`, views subscribe
/// through `sender`; otherwise they open their own sockets. Returns the
/// generation to pass to [`disconnected`].
pub(crate) fn connected(
    conn: ConnId,
    sender: mpsc::UnboundedSender<ClientToServer>,
    multiplexed: bool,
) -> u64 {
    REGISTRY.with_borrow_mut(|registry| {
        registry.generation += 1;
        let generation = registry.generation;
        let slot = registry.slots.entry(conn).or_default();
        slot.link = Some(if multiplexed {
            Link::Mux { generation, sender }
        } else {
            Link::Legacy(Some(generation))
        });
        wake(slot);
        generation
    })
}

/// The user socket of `generation` closed. Its subscriptions are lost; views
/// wait for the next negotiation.
pub(crate) fn disconnected(conn: ConnId, generation: u64) {
    with_slot(conn, |slot| {
        if matches!(slot.link, Some(Link::Mux { generation: current, .. }) if current == generation)
            || matches!(slot.link, Some(Link::Legacy(Some(current))) if current == generation)
        {
            slot.link = Some(Link::Connecting);
            lose_routes(slot);
        }
    });
}

/// The user socket for `conn` stopped retrying (an incompatible server).
pub(crate) fn give_up(conn: ConnId) {
    with_slot(conn, |slot| {
        slot.link = Some(Link::Legacy(None));
        lose_routes(slot);
        wake(slot);
    });
}

/// `conn` was unlinked or its account signed out. Nothing it carried may
/// reach a later account using the same id.
pub(crate) fn forget(conn: ConnId) {
    REGISTRY.with_borrow_mut(|registry| {
        if let Some(mut slot) = registry.slots.remove(&conn) {
            lose_routes(&mut slot);
        }
    });
}

/// Deliver a subscription frame from `conn`'s user socket to its view.
/// Returns the frame back when it is not a subscription frame.
pub(crate) fn route(conn: ConnId, frame: ServerToClient) -> Option<ServerToClient> {
    let (id, event) = match frame {
        ServerToClient::Subscribed {
            subscription_id,
            error,
        } => (
            subscription_id,
            error.map_or(RouteEvent::Subscribed, RouteEvent::Ended),
        ),
        ServerToClient::Session {
            subscription_id,
            message,
        } => (subscription_id, RouteEvent::Message(message)),
        ServerToClient::SubscriptionEnded {
            subscription_id,
            reason,
        } => (subscription_id, RouteEvent::Ended(reason)),
        other => return Some(other),
    };
    with_slot(conn, |slot| {
        let route = if matches!(event, RouteEvent::Ended(_)) {
            slot.routes.remove(&id)
        } else {
            slot.routes.get(&id).cloned()
        };
        // A frame for an id no view holds (one it already left) is dropped.
        if let Some(route) = route {
            let _ = route.unbounded_send(event);
        }
    });
    None
}

/// A live multiplexed link to subscribe through.
pub(crate) struct MuxLink {
    conn: ConnId,
    generation: u64,
    sender: mpsc::UnboundedSender<ClientToServer>,
}

/// Which path a view of `conn` should use: `Some` to subscribe on the user
/// socket, `None` for its own socket. Waits while the user socket negotiates.
pub(crate) async fn resolve(conn: ConnId) -> Option<MuxLink> {
    let mut timeout = None;
    loop {
        let waiter = with_slot(conn, |slot| match &slot.link {
            Some(Link::Mux { generation, sender }) => Ok(Some(MuxLink {
                conn,
                generation: *generation,
                sender: sender.clone(),
            })),
            Some(Link::Legacy(_)) => Ok(None),
            Some(Link::Connecting) | None => {
                let (tx, rx) = oneshot::channel();
                slot.waiters.push(tx);
                Err(rx)
            }
        });
        let waiter = match waiter {
            Ok(link) => return link,
            Err(waiter) => waiter,
        };
        let limit = timeout
            .take()
            .unwrap_or_else(|| gloo::timers::future::TimeoutFuture::new(RESOLVE_TIMEOUT_MS));
        match select(waiter, limit).await {
            Either::Left((Ok(()), rest)) => timeout = Some(rest),
            // Forgotten while waiting, or still negotiating after the limit.
            Either::Left((Err(_), _)) | Either::Right(_) => return None,
        }
    }
}

/// One view's subscription. Dropping it leaves the subscription.
pub(crate) struct Subscription {
    conn: ConnId,
    id: Uuid,
    sender: mpsc::UnboundedSender<ClientToServer>,
    events: mpsc::UnboundedReceiver<RouteEvent>,
}

impl Subscription {
    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    /// The user socket's sender, for this subscription's `Session` frames.
    pub(crate) fn sender(&self) -> mpsc::UnboundedSender<ClientToServer> {
        self.sender.clone()
    }

    pub(crate) async fn next(&mut self) -> Option<RouteEvent> {
        futures_util::StreamExt::next(&mut self.events).await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Only a subscription the server may still hold is left explicitly;
        // one that ended or was refused already has no server state.
        if with_slot(self.conn, |slot| slot.routes.remove(&self.id)).is_some() {
            let _ = self.sender.unbounded_send(ClientToServer::Unsubscribe {
                subscription_id: self.id,
            });
        }
    }
}

/// Subscribe to `session_id` on `link`. `None` when the link has since
/// dropped; the caller then reconnects as after any lost connection.
pub(crate) fn subscribe(
    link: MuxLink,
    session_id: Uuid,
    replay_after: Option<String>,
    resuming: bool,
) -> Option<Subscription> {
    let id = Uuid::new_v4();
    let (route, events) = mpsc::unbounded();
    let current = with_slot(link.conn, |slot| {
        let current = matches!(
            slot.link,
            Some(Link::Mux { generation, .. }) if generation == link.generation
        );
        if current {
            slot.routes.insert(id, route);
        }
        current
    });
    let subscription = Subscription {
        conn: link.conn,
        id,
        sender: link.sender,
        events,
    };
    if !current {
        return None;
    }
    let request = ClientToServer::Subscribe {
        subscription_id: id,
        session_id,
        replay_after,
        resuming,
    };
    subscription.sender.unbounded_send(request).ok()?;
    Some(subscription)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn conn(n: u32) -> ConnId {
        ConnId::linked(1000 + n)
    }

    fn link(conn: ConnId) -> MuxLink {
        resolve(conn)
            .now_or_never()
            .expect("a negotiated link resolves at once")
            .expect("multiplexed")
    }

    #[test]
    fn frames_reach_only_their_subscription_and_leaving_unsubscribes() {
        let conn = conn(1);
        let (sender, mut wire) = mpsc::unbounded();
        connected(conn, sender, true);
        let session = Uuid::new_v4();
        let mut first = subscribe(link(conn), session, None, false).unwrap();
        let mut second = subscribe(link(conn), session, Some("t".into()), true).unwrap();
        assert_ne!(first.id(), second.id(), "every subscribe uses a fresh id");
        assert!(matches!(
            wire.try_recv().ok(),
            Some(ClientToServer::Subscribe { subscription_id, .. }) if subscription_id == first.id()
        ));
        assert!(matches!(
            wire.try_recv().ok(),
            Some(ClientToServer::Subscribe {
                replay_after: Some(_),
                resuming: true,
                ..
            })
        ));

        let frame = ServerToClient::Session {
            subscription_id: second.id(),
            message: Box::new(ServerToClient::PermissionCancelled {
                request_id: "r".into(),
            }),
        };
        assert!(route(conn, frame).is_none());
        assert!(matches!(
            second.next().now_or_never(),
            Some(Some(RouteEvent::Message(_)))
        ));
        assert!(first.next().now_or_never().is_none(), "isolated per id");
        assert!(route(conn, ServerToClient::SessionListChanged).is_some());

        let id = first.id();
        drop(first);
        assert!(matches!(
            wire.try_recv().ok(),
            Some(ClientToServer::Unsubscribe { subscription_id }) if subscription_id == id
        ));
        forget(conn);
    }

    #[test]
    fn a_drop_loses_routes_and_ended_or_refused_ids_are_not_unsubscribed() {
        let conn = conn(2);
        let (sender, mut wire) = mpsc::unbounded();
        let generation = connected(conn, sender, true);
        let stale = link(conn);
        let mut refused = subscribe(link(conn), Uuid::new_v4(), None, false).unwrap();
        let mut lost = subscribe(link(conn), Uuid::new_v4(), None, false).unwrap();
        while wire.try_recv().is_ok() {}

        route(
            conn,
            ServerToClient::Subscribed {
                subscription_id: refused.id(),
                error: Some("Access denied".into()),
            },
        );
        assert!(matches!(
            refused.next().now_or_never(),
            Some(Some(RouteEvent::Ended(message))) if message == "Access denied"
        ));
        drop(refused);
        assert!(wire.try_recv().is_err(), "a refused id is not left");

        disconnected(conn, generation);
        assert!(matches!(
            lost.next().now_or_never(),
            Some(Some(RouteEvent::Lost))
        ));
        assert!(
            subscribe(stale, Uuid::new_v4(), None, false).is_none(),
            "a link from before the drop cannot subscribe"
        );
        forget(conn);
    }

    #[test]
    fn a_server_without_subscriptions_keeps_views_on_their_own_sockets() {
        let conn = conn(3);
        let (sender, _wire) = mpsc::unbounded();
        connected(conn, sender, false);
        assert!(resolve(conn).now_or_never().unwrap().is_none());
        forget(conn);
    }
}
