//! Deduplicate persisted transcript rows across replay and live delivery.
//! During replay keep the full overlap window, independent of render budget.
//! At the replay boundary release live-only IDs and retain the snapshot's IDs
//! until reconnect, so arbitrarily late live copies can still be recognized.
//! Ordinary live traffic uses a bounded tail. Legacy frames keep the timestamp
//! and content heuristic and never collapse identical rows in their own batch.

use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use uuid::Uuid;

use crate::components::renderers::message::RenderedMessage;

const REMEMBERED_ROWS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RowKey {
    Durable(Uuid),
    Legacy(u64),
}

#[derive(Default)]
pub(crate) struct PersistedRows {
    order: VecDeque<RowKey>,
    counts: HashMap<RowKey, u32>,
    replay_ids: HashSet<Uuid>,
    live_during_replay: Option<HashSet<Uuid>>,
}

impl PersistedRows {
    pub(crate) fn begin_replay(&mut self) {
        self.replay_ids.clear();
        self.live_during_replay = Some(HashSet::new());
    }

    pub(crate) fn finish_replay(&mut self) {
        self.live_during_replay = None;
    }

    fn key(message: &RenderedMessage) -> Option<RowKey> {
        if let Some(id) = message.message_id() {
            return Some(RowKey::Durable(id));
        }
        let at = message.raw_iso()?;
        let mut hasher = DefaultHasher::new();
        (at, message.content()).hash(&mut hasher);
        Some(RowKey::Legacy(hasher.finish()))
    }

    fn remember(&mut self, key: RowKey) {
        *self.counts.entry(key).or_default() += 1;
        self.order.push_back(key);
        if self.order.len() <= REMEMBERED_ROWS {
            return;
        }
        if let Some(oldest) = self.order.pop_front() {
            if let Entry::Occupied(mut count) = self.counts.entry(oldest) {
                *count.get_mut() -= 1;
                if *count.get() == 0 {
                    count.remove();
                }
            }
        }
    }

    /// Whether the live `message` was already delivered, typically by a
    /// replay that read it first. Otherwise it is remembered.
    pub(crate) fn seen_live(&mut self, message: &RenderedMessage) -> bool {
        let Some(key) = Self::key(message) else {
            return false;
        };
        if let RowKey::Durable(id) = key {
            if self.replay_ids.contains(&id)
                || self
                    .live_during_replay
                    .as_mut()
                    .is_some_and(|seen| !seen.insert(id))
            {
                return true;
            }
        }
        if self.counts.contains_key(&key) {
            return true;
        }
        self.remember(key);
        false
    }

    /// The rows of a replay `batch` not already delivered, typically because
    /// they arrived live while the replay was being read. The rows kept are
    /// remembered.
    pub(crate) fn unseen_replay(&mut self, batch: Vec<RenderedMessage>) -> Vec<RenderedMessage> {
        let keyed: Vec<_> = batch
            .into_iter()
            .map(|row| (Self::key(&row), row))
            .filter(|(key, _)| match key {
                Some(RowKey::Durable(id)) => {
                    self.replay_ids.insert(*id)
                        && !self
                            .live_during_replay
                            .as_ref()
                            .is_some_and(|seen| seen.contains(id))
                        && !self.counts.contains_key(&RowKey::Durable(*id))
                }
                Some(key) => !self.counts.contains_key(key),
                None => true,
            })
            .collect();
        keyed
            .into_iter()
            .map(|(key, row)| {
                if let Some(key) = key {
                    self.remember(key);
                }
                row
            })
            .collect()
    }

    /// Forget everything, when the transcript restarts from a full replay.
    pub(crate) fn clear(&mut self) {
        self.begin_replay();
        self.order.clear();
        self.counts.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::PortalMeta;

    const REPLY: &str = r#"{"type":"assistant"}"#;
    const AT: &str = "2026-12-19T12:00:00.000001";

    fn row(content: &str, at: Option<&str>) -> RenderedMessage {
        RenderedMessage::new(
            content.to_string(),
            at.map(|at| PortalMeta {
                created_at: Some(at.to_string()),
                ..Default::default()
            }),
        )
    }

    fn identified(id: u128, body: &str) -> RenderedMessage {
        RenderedMessage::new(
            body.into(),
            Some(PortalMeta {
                message_id: Some(Uuid::from_u128(id)),
                created_at: Some(AT.into()),
                ..Default::default()
            }),
        )
    }

    #[test]
    fn distinct_identical_rows_survive_but_changed_or_repeated_copies_do_not() {
        let mut seen = PersistedRows::default();
        seen.begin_replay();
        assert!(!seen.seen_live(&identified(1, REPLY)));
        let kept = seen.unseen_replay(vec![
            identified(1, "{}"),
            identified(2, REPLY),
            identified(2, "{}"),
        ]);
        assert_eq!(kept.len(), 1);
        assert_ne!(identified(1, REPLY).row_key(), kept[0].row_key());
        seen.finish_replay();
        assert!(seen.seen_live(&identified(2, "{}")));
        assert!(!seen.seen_live(&identified(3, REPLY)));
    }

    #[test]
    fn durable_overlap_can_exceed_the_live_tail_in_either_order() {
        let mut seen = PersistedRows::default();
        seen.begin_replay();
        for n in 0..=REMEMBERED_ROWS as u128 {
            assert!(!seen.seen_live(&identified(n, REPLY)));
        }
        assert!(seen.unseen_replay(vec![identified(0, "{}")]).is_empty());
        let batch = (10000..=10000 + REMEMBERED_ROWS as u128)
            .map(|n| identified(n, REPLY))
            .collect();
        assert_eq!(seen.unseen_replay(batch).len(), REMEMBERED_ROWS + 1);
        seen.finish_replay();
        assert!(seen.live_during_replay.is_none());
        assert!(seen.seen_live(&identified(10000, "{}")));
    }

    fn numbered(index: usize) -> RenderedMessage {
        row(
            &format!("{{\"n\":{index}}}"),
            Some(&format!("2026-12-19T12:00:00.{index:06}")),
        )
    }

    #[test]
    fn a_replayed_row_seen_live_is_dropped() {
        let mut seen = PersistedRows::default();
        assert_eq!(seen.unseen_replay(vec![row(REPLY, Some(AT))]).len(), 1);
        assert!(seen.seen_live(&row(REPLY, Some(AT))));
        // A different row at the same instant, or the same text later, is new.
        assert!(!seen.seen_live(&row(r#"{"type":"result"}"#, Some(AT))));
        assert!(!seen.seen_live(&row(REPLY, Some("2026-12-19T12:00:00.000002"))));
        // Without a server timestamp nothing identifies the row.
        assert!(!seen.seen_live(&row(REPLY, None)));
        assert!(!seen.seen_live(&row(REPLY, None)));
    }

    #[test]
    fn live_rows_are_dropped_from_replay_however_many_overlap() {
        let mut seen = PersistedRows::default();
        for index in 0..1000 {
            assert!(!seen.seen_live(&numbered(index)));
        }
        let mut batch = vec![row(REPLY, Some(AT))];
        batch.extend((0..1000).map(numbered));
        let fresh = seen.unseen_replay(batch);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].content(), REPLY);
    }

    #[test]
    fn a_replay_keeps_its_own_identical_rows_and_unstamped_rows() {
        let mut seen = PersistedRows::default();
        let batch = vec![row(REPLY, Some(AT)), row(REPLY, Some(AT)), row(REPLY, None)];
        assert_eq!(seen.unseen_replay(batch).len(), 3);
        let batch = vec![row(REPLY, Some(AT)), row(REPLY, None)];
        let fresh = seen.unseen_replay(batch);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].raw_iso(), None);
    }

    #[test]
    fn the_oldest_rows_are_forgotten_past_capacity() {
        let mut seen = PersistedRows::default();
        for index in 0..=REMEMBERED_ROWS {
            seen.seen_live(&numbered(index));
        }
        assert_eq!(seen.order.len(), REMEMBERED_ROWS);
        assert!(!seen.seen_live(&numbered(0)));
        assert!(seen.seen_live(&numbered(REMEMBERED_ROWS)));
    }

    #[test]
    fn a_truncated_replay_rebuilds_from_rows_seen_live() {
        let mut seen = PersistedRows::default();
        assert!(!seen.seen_live(&numbered(1)));
        // The view clears both the transcript and the index before an
        // authoritative replacement window.
        seen.clear();
        assert_eq!(seen.unseen_replay(vec![numbered(1), numbered(2)]).len(), 2);
        assert!(seen.seen_live(&numbered(1)));
    }
}
