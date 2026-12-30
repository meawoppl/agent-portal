//! Web/user client registries and broadcast fanout, including the
//! everything-connected shutdown broadcast.

use dashmap::DashMap;
use shared::{ServerToClient, ServerToLauncher, ServerToProxy};
use std::hash::Hash;
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

use super::{SessionId, SessionManager, WebClientSender};

/// Serialize the common frame once. The socket writer can still apply
/// viewer-specific rules before releasing these bytes.
fn fanout_to_clients<K: Eq + Hash + std::borrow::Borrow<Q>, Q: Eq + Hash + ?Sized>(
    registry: &DashMap<K, Vec<WebClientSender>>,
    key: &Q,
    msg: ServerToClient,
) {
    let Some(clients) = registry.get(key).map(|entry| entry.value().clone()) else {
        return;
    };
    let json: axum::extract::ws::Utf8Bytes = match serde_json::to_string(&msg) {
        Ok(json) => json.into(),
        Err(error) => {
            warn!("WebSocket fanout encoding failed: {error}");
            for client in clients {
                client.cancel();
            }
            return;
        }
    };
    let msg = Arc::new(msg);
    let failed: Vec<_> = clients
        .into_iter()
        .filter(|client| client.send_shared(msg.clone(), json.clone()).is_err())
        .collect();
    if !failed.is_empty() {
        registry.remove_if_mut(key, |_, clients| {
            clients.retain(|client| !failed.iter().any(|dead| client.same_channel(dead)));
            clients.is_empty()
        });
    }
}

impl SessionManager {
    /// Number of live proxy connections. Registry representation stays private
    /// so callers cannot bypass generation-guarded lifecycle operations.
    pub fn connected_proxy_count(&self) -> usize {
        self.sessions.len()
    }

    /// Total number of live user-level web client connections.
    pub fn connected_web_client_count(&self) -> usize {
        self.user_clients
            .iter()
            .map(|entry| entry.value().len())
            .sum()
    }

    /// Whether any user currently has a live web client connection.
    pub fn has_any_user_clients(&self) -> bool {
        !self.user_clients.is_empty()
    }

    pub fn add_web_client(&self, session_key: SessionId, sender: WebClientSender) {
        info!("Adding web client for session: {}", session_key);
        self.web_clients
            .entry(session_key)
            .or_default()
            .push(sender);
    }

    pub fn broadcast_to_web_clients(&self, session_key: &uuid::Uuid, msg: ServerToClient) {
        // Followers re-read persisted history on a wake; ephemeral frames (live
        // token deltas) add nothing to it, and at token rate would turn every
        // streamed chunk into follower DB reads.
        if !matches!(msg, ServerToClient::Ephemeral { .. }) {
            let _ = self.follow_wakes.send(*session_key);
        }
        if super::attention_push::affects_attention(&msg) {
            self.invalidate_attention(*session_key);
        }
        fanout_to_clients(&self.web_clients, session_key, msg);
    }

    /// Eagerly remove `sender`'s connection from a session's web-client
    /// registry when its socket task ends, dropping the map entry once the
    /// last client leaves.
    ///
    /// WHY: presence must not contain dead senders. Connection counts and
    /// fanout read these registries; without eager removal, disconnected
    /// clients linger until the next failed send prunes them. The lazy prune in
    /// `fanout_to_clients` stays as a backstop.
    pub fn remove_web_client(&self, session_key: &uuid::Uuid, sender: &WebClientSender) {
        self.web_clients.remove_if_mut(session_key, |_, clients| {
            clients.retain(|c| !c.same_channel(sender));
            clients.is_empty()
        });
    }

    pub fn add_user_client(&self, user_id: Uuid, sender: WebClientSender) {
        info!("Adding web client for user: {}", user_id);
        self.user_clients.entry(user_id).or_default().push(sender);
    }

    pub fn broadcast_to_user(&self, user_id: &Uuid, msg: ServerToClient) {
        fanout_to_clients(&self.user_clients, user_id, msg);
    }

    /// Eagerly remove `sender`'s connection from a user's client registry
    /// when its socket task ends, dropping the map entry once the user's
    /// last client leaves.
    ///
    /// WHY: presence must not contain dead senders. Connection counts and fanout read
    /// `user_clients`; without eager removal, a disconnected client remains
    /// registered until a failed send prunes it. The lazy prune in `fanout_to_clients`
    /// stays as a backstop.
    pub fn remove_user_client(&self, user_id: &Uuid, sender: &WebClientSender) {
        self.user_clients.remove_if_mut(user_id, |_, clients| {
            clients.retain(|c| !c.same_channel(sender));
            clients.is_empty()
        });
    }

    pub fn get_all_user_ids(&self) -> Vec<Uuid> {
        self.user_clients.iter().map(|r| *r.key()).collect()
    }

    /// Whether `user_id` has a live client connection. Connection presence
    /// alone does not establish that a person is viewing a conversation.
    pub fn has_user_client(&self, user_id: Uuid) -> bool {
        self.user_clients
            .get(&user_id)
            .is_some_and(|clients| !clients.value().is_empty())
    }

    /// Broadcast a shutdown message to all connected clients of every type.
    pub fn broadcast_shutdown(&self, reason: String, reconnect_delay_ms: u64) {
        let proxy_msg = ServerToProxy::ServerShutdown {
            reason: reason.clone(),
            reconnect_delay_ms,
        };
        // Collect keys first, then send through the evicting path: a direct
        // send off the iter guard would bypass dead-connection eviction, and
        // eviction must not run under the shard lock the iterator holds.
        let session_keys: Vec<_> = self.sessions.iter().map(|e| *e.key()).collect();
        for key in session_keys {
            self.send_to_connected_session(&key, proxy_msg.clone());
        }

        let client_msg = ServerToClient::ServerShutdown {
            reason: reason.clone(),
            reconnect_delay_ms,
        };
        let sessions: Vec<_> = self.web_clients.iter().map(|entry| *entry.key()).collect();
        for key in sessions {
            fanout_to_clients(&self.web_clients, &key, client_msg.clone());
        }
        for user_id in self.get_all_user_ids() {
            fanout_to_clients(&self.user_clients, &user_id, client_msg.clone());
        }

        let launcher_msg = ServerToLauncher::ServerShutdown {
            reason,
            reconnect_delay_ms,
        };
        let launcher_ids: Vec<_> = self.launchers.iter().map(|e| *e.key()).collect();
        for id in launcher_ids {
            self.send_to_launcher(&id, launcher_msg.clone());
        }
    }
}

#[cfg(test)]
mod tests {

    const SESSION: uuid::Uuid = uuid::Uuid::from_u128(1);

    use super::super::test_support::make_client_msg;
    use super::*;

    #[tokio::test]
    async fn fanout_reuses_serialized_bytes_and_cancels_only_the_full_connection() {
        use super::super::outbound::Delivery;

        let mgr = SessionManager::new();
        let (slow, mut slow_rx) = super::super::conn_channel(1);
        let (fast, mut fast_rx) = super::super::conn_channel(2);
        mgr.add_web_client(SESSION.into(), slow.clone());
        mgr.add_web_client(SESSION.into(), fast);

        mgr.broadcast_to_web_clients(&SESSION, make_client_msg());
        let Some(Delivery::Shared { value, json }) = fast_rx.recv_delivery().await else {
            panic!("expected pre-encoded fanout");
        };
        let Some(Delivery::Shared {
            value: other,
            json: other_json,
        }) = slow_rx.recv_delivery().await
        else {
            panic!("expected pre-encoded fanout");
        };
        assert!(Arc::ptr_eq(&value, &other));
        assert_eq!(json.as_str().as_ptr(), other_json.as_str().as_ptr());

        mgr.broadcast_to_web_clients(&SESSION, make_client_msg());
        mgr.broadcast_to_web_clients(&SESSION, make_client_msg());
        assert!(slow_rx.cancellation_token().is_cancelled());
        assert!(!fast_rx.cancellation_token().is_cancelled());
        assert_eq!(mgr.web_clients.get(&SESSION).unwrap().len(), 1);
        assert!(slow.send(make_client_msg()).is_err());
    }

    #[test]
    fn broadcast_to_web_clients() {
        let mgr = SessionManager::new();
        let (tx1, mut rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, mut rx2) = crate::handlers::websocket::conn_channel(64);

        mgr.add_web_client(SESSION.into(), tx1);
        mgr.add_web_client(SESSION.into(), tx2);

        mgr.broadcast_to_web_clients(&SESSION, make_client_msg());

        assert!(matches!(
            rx1.try_recv().unwrap(),
            ServerToClient::AgentOutput { .. }
        ));
        assert!(matches!(
            rx2.try_recv().unwrap(),
            ServerToClient::AgentOutput { .. }
        ));
    }

    #[test]
    fn broadcast_removes_closed_clients() {
        let mgr = SessionManager::new();
        let (tx1, rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, mut rx2) = crate::handlers::websocket::conn_channel(64);

        mgr.add_web_client(SESSION.into(), tx1);
        mgr.add_web_client(SESSION.into(), tx2);

        drop(rx1);

        mgr.broadcast_to_web_clients(&SESSION, make_client_msg());

        assert!(matches!(
            rx2.try_recv().unwrap(),
            ServerToClient::AgentOutput { .. }
        ));

        let clients = mgr.web_clients.get(&SESSION).unwrap();
        assert_eq!(clients.len(), 1);
    }

    #[test]
    fn broadcast_delivers_when_last_client_closed() {
        // A disconnected last recipient must neither consume nor block
        // delivery to the other clients.
        let mgr = SessionManager::new();
        let (tx1, mut rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, mut rx2) = crate::handlers::websocket::conn_channel(64);
        let (tx3, rx3) = crate::handlers::websocket::conn_channel(64);

        mgr.add_web_client(SESSION.into(), tx1);
        mgr.add_web_client(SESSION.into(), tx2);
        mgr.add_web_client(SESSION.into(), tx3);

        drop(rx3);

        mgr.broadcast_to_web_clients(&SESSION, make_client_msg());

        assert!(matches!(
            rx1.try_recv().unwrap(),
            ServerToClient::AgentOutput { .. }
        ));
        assert!(matches!(
            rx2.try_recv().unwrap(),
            ServerToClient::AgentOutput { .. }
        ));
        let clients = mgr.web_clients.get(&SESSION).unwrap();
        assert_eq!(clients.len(), 2);
    }

    #[test]
    fn broadcast_to_user() {
        let mgr = SessionManager::new();
        let user_id = Uuid::new_v4();
        let (tx, mut rx) = crate::handlers::websocket::conn_channel(64);

        mgr.add_user_client(user_id, tx);
        mgr.broadcast_to_user(&user_id, make_client_msg());

        assert!(matches!(
            rx.try_recv().unwrap(),
            ServerToClient::AgentOutput { .. }
        ));
    }

    #[test]
    fn broadcast_shutdown_reaches_all() {
        let mgr = SessionManager::new();
        let (session_tx, mut session_rx) = crate::handlers::websocket::conn_channel(64);
        let (web_tx, mut web_rx) = crate::handlers::websocket::conn_channel(64);
        let (user_tx, mut user_rx) = crate::handlers::websocket::conn_channel(64);

        mgr.register_session(
            SESSION.into(),
            session_tx,
            tokio_util::sync::CancellationToken::new(),
        );
        mgr.add_web_client(SESSION.into(), web_tx);
        mgr.add_user_client(Uuid::new_v4(), user_tx);

        mgr.broadcast_shutdown("test".into(), 1000);

        assert!(matches!(
            session_rx.try_recv().unwrap(),
            ServerToProxy::ServerShutdown { .. }
        ));
        assert!(matches!(
            web_rx.try_recv().unwrap(),
            ServerToClient::ServerShutdown { .. }
        ));
        assert!(matches!(
            user_rx.try_recv().unwrap(),
            ServerToClient::ServerShutdown { .. }
        ));
    }

    #[test]
    fn remove_web_client_drops_entry_when_empty() {
        let mgr = SessionManager::new();
        let (tx1, _rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, _rx2) = crate::handlers::websocket::conn_channel(64);

        mgr.add_web_client(SESSION.into(), tx1.clone());
        mgr.add_web_client(SESSION.into(), tx2.clone());

        // Removing one sender leaves the other and keeps the entry.
        mgr.remove_web_client(&SESSION, &tx1);
        assert_eq!(mgr.web_clients.get(&SESSION).unwrap().len(), 1);

        // Removing the last sender drops the map entry entirely, so presence
        // checks (map contains session) stay correct.
        mgr.remove_web_client(&SESSION, &tx2);
        assert!(mgr.web_clients.get(&SESSION).is_none());
    }

    #[test]
    fn remove_user_client_drops_entry_when_empty() {
        let mgr = SessionManager::new();
        let user_id = Uuid::new_v4();
        let (tx1, _rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, _rx2) = crate::handlers::websocket::conn_channel(64);

        mgr.add_user_client(user_id, tx1.clone());
        mgr.add_user_client(user_id, tx2.clone());

        mgr.remove_user_client(&user_id, &tx1);
        assert_eq!(mgr.user_clients.get(&user_id).unwrap().len(), 1);

        mgr.remove_user_client(&user_id, &tx2);
        assert!(mgr.user_clients.get(&user_id).is_none());
        // Presence query must no longer see the user.
        assert!(!mgr.get_all_user_ids().contains(&user_id));
    }

    #[test]
    fn has_user_client_presence() {
        let mgr = SessionManager::new();
        let present = Uuid::new_v4();
        let absent = Uuid::new_v4();
        let (tx, _rx) = crate::handlers::websocket::conn_channel(64);

        assert!(!mgr.has_user_client(present));
        mgr.add_user_client(present, tx);
        assert!(mgr.has_user_client(present));
        // A user with no registered client (never added) is absent.
        assert!(!mgr.has_user_client(absent));
    }

    #[test]
    fn has_user_client_false_after_prune_empties_vec() {
        // A dead sender pruned to an empty vec must read as "no live client"
        // so the push dispatcher does not wrongly suppress (§8.2).
        let mgr = SessionManager::new();
        let user = Uuid::new_v4();
        let (tx, rx) = crate::handlers::websocket::conn_channel(64);
        mgr.add_user_client(user, tx);
        drop(rx);
        // Prune the dead sender via a fanout (fanout removes closed senders).
        mgr.broadcast_to_user(&user, make_client_msg());
        assert!(!mgr.has_user_client(user));
    }

    #[test]
    fn get_all_user_ids() {
        let mgr = SessionManager::new();
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let (tx1, _rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, _rx2) = crate::handlers::websocket::conn_channel(64);

        mgr.add_user_client(id1, tx1);
        mgr.add_user_client(id2, tx2);

        let ids = mgr.get_all_user_ids();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&id1));
        assert!(ids.contains(&id2));
    }
}
