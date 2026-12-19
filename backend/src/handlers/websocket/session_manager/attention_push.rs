//! Requests for a user's attention snapshot.
//!
//! `background::watch_session_attention` is the only sender of
//! `ServerToClient::SessionAttention`, so a socket sees snapshots in the order
//! they were taken. A socket that needs one immediately (after `Hello`) asks
//! the watcher through this queue instead of sending its own. A snapshot sent
//! from the socket task could overtake or trail the watcher's and leave the
//! browser showing an older state.

use uuid::Uuid;

use super::SessionManager;

impl SessionManager {
    /// Ask the attention watcher to send `user_id` a full snapshot now, even
    /// if nothing changed since its last one.
    pub fn request_attention_snapshot(&self, user_id: Uuid) {
        self.attention_resyncs.insert(user_id);
        self.attention_wake.notify_one();
    }

    /// Users waiting for a snapshot, removed from the queue.
    pub fn take_attention_resyncs(&self) -> Vec<Uuid> {
        let users: Vec<Uuid> = self.attention_resyncs.iter().map(|id| *id).collect();
        for user in &users {
            self.attention_resyncs.remove(user);
        }
        users
    }

    /// Resolves after the next `request_attention_snapshot`. A request made
    /// while nothing waits is kept, so it is never missed.
    pub async fn attention_requested(&self) {
        self.attention_wake.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_wakes_the_watcher_and_is_taken_once() {
        let manager = SessionManager::new();
        let user = Uuid::new_v4();
        manager.request_attention_snapshot(user);
        manager.request_attention_snapshot(user);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            manager.attention_requested(),
        )
        .await
        .expect("a request made before waiting still wakes the watcher");
        assert_eq!(manager.take_attention_resyncs(), vec![user]);
        assert!(manager.take_attention_resyncs().is_empty());
    }
}
