//! Replay/live overlap.
//!
//! The server registers a view for live frames before it reads the history it
//! replays, so a row persisted in between arrives twice: once live and once
//! in the replay batch, in either order, and any number of rows can overlap.
//! Frames carry no row id, so a persisted row is identified by its server
//! timestamp (microseconds) together with its content. Content is the parsed
//! JSON re-serialized with sorted keys, so wire key order does not matter.
//!
//! The index is kept apart from the transcript because the render budget
//! trims rendered rows long before an overlap of that size ends; checking the
//! transcript alone would re-append trimmed rows after newer ones.
//!
//! This is a heuristic with a safe failure direction. A row whose live and
//! replayed content differ is not matched and renders twice, as it would
//! without deduplication. Two distinct rows match only if they share both the
//! microsecond timestamp and the content, and a replay batch never collapses
//! its own rows. Rows without a server timestamp (optimistic sends, error
//! envelopes) are never treated as duplicates.

use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

use crate::components::message_renderer::RenderedMessage;

/// How many recent persisted rows are remembered. An overlap spans the rows
/// persisted while one replay was being read. The bound is best effort: it
/// exceeds the default retention count (1000) that caps a replay, but
/// retention is configurable, and a row overlapping past it renders twice.
const REMEMBERED_ROWS: usize = 4096;

/// Recently delivered persisted rows, by a hash of timestamp and content.
#[derive(Default)]
pub(crate) struct PersistedRows {
    order: VecDeque<u64>,
    counts: HashMap<u64, u32>,
}

impl PersistedRows {
    fn key(message: &RenderedMessage) -> Option<u64> {
        let at = message.raw_iso()?;
        let mut hasher = DefaultHasher::new();
        (at, message.content()).hash(&mut hasher);
        Some(hasher.finish())
    }

    fn remember(&mut self, key: u64) {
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
            .filter(|(key, _)| key.is_none_or(|key| !self.counts.contains_key(&key)))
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
