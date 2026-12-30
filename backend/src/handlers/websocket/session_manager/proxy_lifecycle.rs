//! Proxy connection lifecycle: registration with generation tracking,
//! stale-safe unregistration, and user-initiated disconnect.

use std::sync::atomic::Ordering;

use shared::ServerToProxy;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::{ProxyConnection, ProxySender, SessionId, SessionManager};

impl SessionManager {
    /// Pin the current connection while publishing or consuming a checkpoint.
    /// Superseding a socket takes the same shard's write lock.
    pub(crate) fn with_permission_proxy<T>(
        &self,
        key: &uuid::Uuid,
        expected_socket: Option<u64>,
        work: impl FnOnce(&ProxyConnection) -> T,
    ) -> Option<T> {
        let proxy = self.sessions.get(key)?;
        if expected_socket.is_some_and(|gen| gen != proxy.gen) {
            return None;
        }
        Some(work(&proxy))
    }

    /// Whether a proxy is currently registered for `session_key`.
    pub fn is_proxy_connected(&self, session_key: &uuid::Uuid) -> bool {
        self.sessions.contains_key(session_key)
    }

    /// Register a proxy connection for a session. Returns a generation number
    /// that must be passed to `unregister_session` to prevent stale cleanup
    /// from removing a newer connection. `cancel` is the socket task's
    /// cancellation token; the manager fires it to force-close a connection
    /// whose channel has died (see `evict_dead_connection`).
    pub fn register_session(
        &self,
        session_key: SessionId,
        sender: ProxySender,
        cancel: CancellationToken,
    ) -> u64 {
        let gen = self.gen_counter.fetch_add(1, Ordering::Relaxed);
        info!("Registering session: {} (gen={})", session_key, gen);

        let pending_count = self.replay_pending_messages(&session_key, &sender);
        if pending_count > 0 {
            info!(
                "Replayed {} pending messages to reconnected proxy for session: {}",
                pending_count, session_key
            );
        }

        let previous = self.sessions.insert(
            session_key,
            ProxyConnection {
                log_span: tracing::Span::current(),
                sender,
                gen,
                permission_generation: uuid::Uuid::new_v4(),
                cancel,
                last_seen: std::sync::atomic::AtomicU64::new(super::liveness::epoch_secs()),
            },
        );
        // The liveness sweep can see only the new registry entry. Cancel the
        // displaced socket now so a half-open predecessor cannot retain its
        // tasks and queued payloads outside that sweep forever.
        if let Some(previous) = previous {
            previous.sender.set_close_reason("superseded");
            previous.cancel.cancel();
        }
        self.invalidate_attention(session_key.as_uuid());
        gen
    }

    /// Unregister a proxy connection. If `gen` is provided, only removes the
    /// entry when it matches the current generation — preventing a stale
    /// connection's cleanup from removing a newer connection's registration.
    /// Pass `None` to force removal (e.g. admin delete).
    pub fn unregister_session(&self, session_key: &uuid::Uuid, gen: Option<u64>) {
        let removed = match gen {
            // Atomic compare-and-remove under one shard lock (the previous
            // separate check-then-remove had a small TOCTOU window).
            Some(expected) => self
                .sessions
                .remove_if(session_key, |_, conn| conn.gen == expected)
                .map(|(_, conn)| conn),
            None => self.sessions.remove(session_key).map(|(_, conn)| conn),
        };
        if let Some(connection) = removed {
            let _context = connection.log_span.enter();
            info!("Unregistering session: {}", session_key);
            self.invalidate_attention(*session_key);
        } else if gen.is_some() {
            info!(
                "Skipping stale unregister for session {} (superseded or already gone)",
                session_key
            );
        }
    }

    /// A send to this registered connection failed: its channel is closed, so
    /// the socket task is dead — or wedged half-open (inbound frames still
    /// arriving, outbound writer gone: the #1256 incident shape). Evict the
    /// registry entry (generation-guarded) and cancel the socket task so the
    /// transport actually closes and the peer's reconnect logic takes over,
    /// instead of the send failure looping silently forever.
    /// Returns whether this call actually removed the entry (false when a
    /// newer generation had already replaced it — the socket is still
    /// cancelled either way).
    pub(super) fn evict_dead_connection(
        &self,
        session_key: &uuid::Uuid,
        gen: u64,
        cancel: &CancellationToken,
    ) -> bool {
        let log_span = self
            .sessions
            .get(session_key)
            .filter(|c| c.gen == gen)
            .map(|c| c.log_span.clone())
            .unwrap_or_else(tracing::Span::none);
        let _context = log_span.enter();
        let removed = self
            .sessions
            .remove_if(session_key, |_, conn| conn.gen == gen)
            .is_some();
        if removed {
            warn!(
                "Evicted dead proxy connection for session {} (gen {}); closing its socket",
                session_key, gen
            );
        }
        cancel.cancel();
        removed
    }

    /// Check whether the given generation is still the current connection for
    /// this session. Used by cleanup code to avoid overwriting a newer
    /// connection's DB status.
    pub fn is_current_connection(&self, session_key: &uuid::Uuid, gen: u64) -> bool {
        self.sessions
            .get(session_key)
            .is_none_or(|conn| conn.gen == gen)
    }

    /// The current connection generation for a session, if a proxy is
    /// registered. Used to bind a tunnel stream to the exact connection it
    /// was opened on.
    pub fn current_connection_gen(&self, session_key: &uuid::Uuid) -> Option<u64> {
        self.sessions.get(session_key).map(|conn| conn.gen)
    }

    /// Stop a directly-connected proxy by sending it a termination message.
    /// The proxy will disconnect without attempting to reconnect.
    /// Returns true if the session was found and the message was sent.
    pub fn disconnect_session(&self, session_id: Uuid) -> bool {
        // Evicting send: a dead channel tears the stale entry down (and
        // closes the socket) instead of lingering half-registered.
        self.send_to_connected_session(
            &session_id,
            ServerToProxy::SessionTerminated {
                reason: "Session stopped by user".to_string(),
            },
        )
    }

    /// Terminate only the proxy present when an authorized shared-host stop
    /// was committed. A subsequent registration belongs to a new execution.
    pub(crate) fn terminate_shared_proxy(&self, session: Uuid, generation: u64) {
        let sender = self
            .sessions
            .get(&session)
            .filter(|connection| connection.gen == generation)
            .map(|connection| (connection.sender.clone(), connection.cancel.clone()));
        if let Some((sender, cancel)) = sender {
            if sender
                .send(ServerToProxy::SessionTerminated {
                    reason: "Shared host workload stopped".into(),
                })
                .is_err()
            {
                cancel.cancel();
            }
        }
    }

    /// Return the set of session keys that currently have a registered proxy connection.
    pub fn registered_session_keys(&self) -> Vec<uuid::Uuid> {
        self.sessions.iter().map(|r| r.key().as_uuid()).collect()
    }
}

#[cfg(test)]
mod tests {

    const SESSION: uuid::Uuid = uuid::Uuid::from_u128(1);

    use super::super::test_support::make_heartbeat;
    use super::*;

    fn register(mgr: &SessionManager, key: &uuid::Uuid, sender: ProxySender) -> u64 {
        mgr.register_session((*key).into(), sender, CancellationToken::new())
    }

    #[test]
    fn reconnect_cancels_the_displaced_socket_only() {
        let manager = SessionManager::new();
        let old = CancellationToken::new();
        let new = CancellationToken::new();
        let (old_tx, _old_rx) = crate::handlers::websocket::conn_channel(4);
        let (new_tx, _new_rx) = crate::handlers::websocket::conn_channel(4);
        let old_gen = manager.register_session(SESSION.into(), old_tx, old.clone());
        manager.register_session(SESSION.into(), new_tx, new.clone());
        assert!(old.is_cancelled());
        assert!(!new.is_cancelled());
        manager.unregister_session(&SESSION, Some(old_gen));
        assert!(!new.is_cancelled());
        assert!(manager.is_proxy_connected(&SESSION));
    }

    #[test]
    fn session_register_and_send() {
        let mgr = SessionManager::new();
        let (tx, mut rx) = crate::handlers::websocket::conn_channel(64);

        register(&mgr, &SESSION, tx);

        assert!(mgr.send_to_session(&SESSION, make_heartbeat()));

        let msg = rx.try_recv().unwrap();
        assert!(matches!(msg, ServerToProxy::Heartbeat));
    }

    #[test]
    fn unregister_removes_session() {
        let mgr = SessionManager::new();
        let (tx, _rx) = crate::handlers::websocket::conn_channel(64);

        let gen = register(&mgr, &SESSION, tx);
        assert!(mgr.sessions.contains_key(&SESSION));

        mgr.unregister_session(&SESSION, Some(gen));
        assert!(!mgr.sessions.contains_key(&SESSION));
    }

    #[test]
    fn unregister_force_removes_without_gen() {
        let mgr = SessionManager::new();
        let (tx, _rx) = crate::handlers::websocket::conn_channel(64);

        register(&mgr, &SESSION, tx);
        assert!(mgr.sessions.contains_key(&SESSION));

        mgr.unregister_session(&SESSION, None);
        assert!(!mgr.sessions.contains_key(&SESSION));
    }

    #[test]
    fn stale_unregister_is_noop() {
        let mgr = SessionManager::new();
        let (tx1, _rx1) = crate::handlers::websocket::conn_channel(64);
        let (tx2, mut rx2) = crate::handlers::websocket::conn_channel(64);

        // Old connection registers
        let old_gen = register(&mgr, &SESSION, tx1);

        // New connection registers (simulates reconnect)
        let _new_gen = register(&mgr, &SESSION, tx2);

        // Old connection's cleanup tries to unregister with stale gen
        mgr.unregister_session(&SESSION, Some(old_gen));

        // Session should still be registered with the new sender
        assert!(mgr.sessions.contains_key(&SESSION));
        assert!(mgr.send_to_session(&SESSION, make_heartbeat()));
        assert!(matches!(rx2.try_recv().unwrap(), ServerToProxy::Heartbeat));
    }

    #[test]
    fn is_current_connection_checks_gen() {
        let mgr = SessionManager::new();
        let (tx1, _rx1) = crate::handlers::websocket::conn_channel(64);

        let gen1 = register(&mgr, &SESSION, tx1);
        assert!(mgr.is_current_connection(&SESSION, gen1));

        let (tx2, _rx2) = crate::handlers::websocket::conn_channel(64);
        let gen2 = register(&mgr, &SESSION, tx2);
        assert!(!mgr.is_current_connection(&SESSION, gen1));
        assert!(mgr.is_current_connection(&SESSION, gen2));
    }

    /// #1256: a send to a registered connection whose channel has died must
    /// evict the entry, fire its cancel token (so the socket task closes the
    /// transport), and still queue the message for the successor.
    #[test]
    fn send_failure_evicts_and_cancels_dead_connection() {
        let mgr = SessionManager::new();
        let (tx, rx) = crate::handlers::websocket::conn_channel(64);
        let cancel = CancellationToken::new();
        mgr.register_session(SESSION.into(), tx, cancel.clone());

        // Kill the receiving side: the socket task is "dead".
        drop(rx);

        // The direct send fails internally; the message is queued for the
        // successor (hence `true`), the dead entry is evicted, and its
        // socket is told to close.
        assert!(mgr.send_to_session(&SESSION, make_heartbeat()));
        assert!(!mgr.sessions.contains_key(&SESSION));
        assert!(cancel.is_cancelled());

        // A reconnect replays the queued message.
        let (tx2, mut rx2) = crate::handlers::websocket::conn_channel(64);
        register(&mgr, &SESSION, tx2);
        assert!(matches!(rx2.try_recv().unwrap(), ServerToProxy::Heartbeat));
    }

    /// The eviction must be generation-guarded: if a successor has already
    /// re-registered by the time the dead connection's send failure is
    /// observed, the successor's entry must survive.
    #[test]
    fn evict_dead_connection_spares_successor() {
        let mgr = SessionManager::new();
        let (tx1, rx1) = crate::handlers::websocket::conn_channel(64);
        let cancel1 = CancellationToken::new();
        let gen1 = mgr.register_session(SESSION.into(), tx1, cancel1.clone());

        let (tx2, mut rx2) = crate::handlers::websocket::conn_channel(64);
        register(&mgr, &SESSION, tx2);

        drop(rx1);
        mgr.evict_dead_connection(&SESSION, gen1, &cancel1);

        // Successor survives and still receives.
        assert!(mgr.sessions.contains_key(&SESSION));
        assert!(mgr.send_to_session(&SESSION, make_heartbeat()));
        assert!(matches!(rx2.try_recv().unwrap(), ServerToProxy::Heartbeat));
        // The dead connection's socket still gets closed.
        assert!(cancel1.is_cancelled());
    }
}
