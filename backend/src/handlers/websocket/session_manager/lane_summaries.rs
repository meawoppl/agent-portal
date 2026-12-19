//! Debounce state for working-group card summaries (see `crate::lane_summaries`).
//!
//! A session has an entry only while a summary is scheduled or after one ran
//! for it; a session found not to need summaries is forgotten, so ungrouped
//! sessions hold nothing between turns.

use super::SessionManager;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct LaneSummaryState {
    scheduled: bool,
    last_started: Option<Instant>,
}

impl SessionManager {
    /// Claim the next summary for `session_id`. Returns how long to wait
    /// before running it, or `None` when one is already scheduled. The wait
    /// is at least `debounce`, so a burst of short turns yields one summary,
    /// and keeps runs at least `min_interval` apart.
    pub(crate) fn schedule_lane_summary(
        &self,
        session_id: Uuid,
        debounce: Duration,
        min_interval: Duration,
    ) -> Option<Duration> {
        let mut entry = self.lane_summaries.entry(session_id.into()).or_default();
        if entry.scheduled {
            return None;
        }
        entry.scheduled = true;
        let spacing = entry.last_started.map_or(Duration::ZERO, |at| {
            min_interval.saturating_sub(at.elapsed())
        });
        Some(debounce.max(spacing))
    }

    /// The scheduled summary is starting: a turn that ends from now on
    /// schedules the next one.
    pub(crate) fn start_lane_summary(&self, session_id: Uuid) {
        if let Some(mut entry) = self.lane_summaries.get_mut(&session_id) {
            entry.scheduled = false;
            entry.last_started = Some(Instant::now());
        }
    }

    /// The session does not need summaries; drop its state.
    pub(crate) fn forget_lane_summary(&self, session_id: Uuid) {
        self.lane_summaries.remove(&session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEBOUNCE: Duration = Duration::from_secs(20);
    const SPACING: Duration = Duration::from_secs(60);

    #[test]
    fn one_summary_is_scheduled_at_a_time_and_runs_are_spaced() {
        let manager = SessionManager::new();
        let id = Uuid::new_v4();
        assert_eq!(
            manager.schedule_lane_summary(id, DEBOUNCE, SPACING),
            Some(DEBOUNCE)
        );
        assert_eq!(manager.schedule_lane_summary(id, DEBOUNCE, SPACING), None);

        manager.start_lane_summary(id);
        let wait = manager
            .schedule_lane_summary(id, DEBOUNCE, SPACING)
            .unwrap();
        assert!(wait > DEBOUNCE && wait <= SPACING, "{wait:?}");
    }

    #[test]
    fn a_forgotten_session_starts_fresh() {
        let manager = SessionManager::new();
        let id = Uuid::new_v4();
        manager.schedule_lane_summary(id, DEBOUNCE, SPACING);
        manager.forget_lane_summary(id);
        assert!(manager.lane_summaries.is_empty());
        assert_eq!(
            manager.schedule_lane_summary(id, DEBOUNCE, SPACING),
            Some(DEBOUNCE)
        );
    }
}
