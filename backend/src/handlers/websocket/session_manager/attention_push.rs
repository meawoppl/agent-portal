//! Work queued for the attention watcher.
//!
//! `background::watch_session_attention` is the only sender of
//! `ServerToClient::SessionAttention`, so a socket sees snapshots in the order
//! they were taken. Other code never sends one; it queues work here instead:
//!
//! - a socket that needs a snapshot now (after `Hello`) requests one;
//! - a write that may change a session's attention marks the session dirty,
//!   and the watcher re-reads only that session's connected members.
//!
//! Either wakes the watcher. A snapshot sent from the socket task instead could
//! overtake or trail the watcher's and leave the browser showing older state.

use shared::ServerToClient;
use uuid::Uuid;

use super::SessionManager;

/// Whether a session frame can change anyone's attention row. Live-only
/// heartbeats arrive many times a turn and never do.
pub(super) fn affects_attention(frame: &ServerToClient) -> bool {
    !matches!(
        frame,
        ServerToClient::Ephemeral { .. }
            | ServerToClient::ToolProgress { .. }
            | ServerToClient::AgentProgress { .. }
    )
}

impl SessionManager {
    /// Ask the attention watcher to send `user_id` a full snapshot, even if
    /// nothing changed since its last one.
    pub fn request_attention_snapshot(&self, user_id: Uuid) {
        self.attention_resyncs.insert(user_id);
        self.attention_wake.notify_one();
    }

    /// Something that feeds `session_id`'s attention changed: a persisted
    /// frame, a permission or approval request, a read receipt, or the proxy
    /// connecting or leaving.
    pub fn invalidate_attention(&self, session_id: Uuid) {
        self.attention_dirty.insert(session_id);
        self.attention_wake.notify_one();
    }

    /// Users waiting for a snapshot, removed from the queue.
    pub fn take_attention_resyncs(&self) -> Vec<Uuid> {
        drain(&self.attention_resyncs)
    }

    /// Sessions marked dirty since the last call, removed from the queue.
    pub fn take_attention_invalidations(&self) -> Vec<Uuid> {
        drain(&self.attention_dirty)
    }

    /// Resolves after the next request or invalidation. One made while
    /// nothing waits is kept, so it is never missed.
    pub async fn attention_requested(&self) {
        self.attention_wake.notified().await;
    }
}

fn drain(set: &dashmap::DashSet<Uuid>) -> Vec<Uuid> {
    let ids: Vec<Uuid> = set.iter().map(|id| *id).collect();
    for id in &ids {
        set.remove(id);
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requests_and_invalidations_wake_the_watcher_and_are_taken_once() {
        let manager = SessionManager::new();
        let (user, session) = (Uuid::new_v4(), Uuid::new_v4());
        manager.request_attention_snapshot(user);
        manager.request_attention_snapshot(user);
        manager.invalidate_attention(session);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            manager.attention_requested(),
        )
        .await
        .expect("work queued before waiting still wakes the watcher");
        assert_eq!(manager.take_attention_resyncs(), vec![user]);
        assert!(manager.take_attention_resyncs().is_empty());
        assert_eq!(manager.take_attention_invalidations(), vec![session]);
        assert!(manager.take_attention_invalidations().is_empty());
    }

    #[test]
    fn persisted_session_frames_invalidate_but_live_heartbeats_do_not() {
        let session = Uuid::new_v4();
        let manager = SessionManager::new();
        manager
            .broadcast_to_web_clients(&session, ServerToClient::AgentProgress { bars: Vec::new() });
        assert!(manager.take_attention_invalidations().is_empty());
        manager.broadcast_to_web_clients(
            &session,
            ServerToClient::PermissionCancelled {
                request_id: "r".into(),
            },
        );
        assert_eq!(manager.take_attention_invalidations(), vec![session]);
    }
}
