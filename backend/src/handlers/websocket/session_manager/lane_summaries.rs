//! One background runner per worker. New requests wake a pending timer;
//! model calls for the same card never race each other.
use super::SessionManager;
use crate::lane_summaries::{Phase, SummaryJob, SUMMARY_DEBOUNCE, SUMMARY_MIN_INTERVAL};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct LaneSummaryState {
    wake: Option<Arc<Notify>>,
    pending: Option<(Phase, Instant)>,
    request: Option<Uuid>,
    active: bool,
    last_started: Option<Instant>,
}

impl LaneSummaryState {
    fn schedule(&mut self, phase: Phase, now: Instant) -> Option<Arc<Notify>> {
        match phase {
            Phase::Intent(id) => {
                self.active = true;
                self.request = Some(id);
            }
            Phase::Working if !self.active || self.pending.is_some() => return None,
            Phase::Outcome => {
                self.active = false;
                if matches!(self.pending, Some((Phase::Outcome, _))) {
                    return None;
                }
            }
            Phase::Working => {}
        }
        let due = match phase {
            Phase::Intent(_) => now,
            _ => (now + SUMMARY_DEBOUNCE).max(
                self.last_started
                    .map_or(now, |at| at + SUMMARY_MIN_INTERVAL),
            ),
        };
        self.pending = Some((phase, due));
        if let Some(wake) = &self.wake {
            wake.notify_one();
            return None;
        }
        let wake = Arc::new(Notify::new());
        self.wake = Some(wake.clone());
        Some(wake)
    }
}

impl SessionManager {
    pub(crate) fn queue_lane_summary(&self, id: Uuid, phase: Phase) -> Option<Arc<Notify>> {
        let key = id.into();
        if phase == Phase::Working {
            return self
                .lane_summaries
                .get_mut(&key)?
                .schedule(phase, Instant::now());
        }
        self.lane_summaries
            .entry(key)
            .or_default()
            .schedule(phase, Instant::now())
    }

    pub(crate) fn next_lane_summary(
        &self,
        id: Uuid,
        runner: &Arc<Notify>,
    ) -> Option<Result<SummaryJob, Duration>> {
        let mut state = self.lane_summaries.get_mut(&id.into())?;
        if !state.wake.as_ref().is_some_and(|w| Arc::ptr_eq(w, runner)) {
            return None;
        }
        let Some((phase, due)) = state.pending else {
            state.wake = None;
            return None;
        };
        let now = Instant::now();
        if due > now {
            return Some(Err(due - now));
        }
        state.pending = None;
        state.last_started = Some(now);
        Some(Ok(SummaryJob {
            phase,
            request: state.request,
        }))
    }

    pub(crate) fn forget_ineligible_lane(&self, id: Uuid, request: Option<Uuid>) {
        self.lane_summaries
            .remove_if(&id.into(), |_, state| state.request == request);
    }

    pub(crate) fn lane_request_is_current(&self, id: Uuid, request: Option<Uuid>) -> bool {
        self.lane_summaries
            .get(&id.into())
            .is_some_and(|state| state.request == request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intent_wakes_a_delayed_outcome_and_progress_coalesces() {
        let now = Instant::now();
        let mut state = LaneSummaryState::default();
        assert!(state.schedule(Phase::Working, now).is_none());
        assert!(state.schedule(Phase::Outcome, now).is_some());
        let id = Uuid::new_v4();
        assert!(state.schedule(Phase::Intent(id), now).is_none());
        state.schedule(Phase::Working, now);
        assert_eq!(state.pending, Some((Phase::Intent(id), now)));
        state.pending = None;
        state.last_started = Some(now);
        state.schedule(Phase::Working, now);
        assert_eq!(
            state.pending,
            Some((Phase::Working, now + SUMMARY_MIN_INTERVAL))
        );
        state.schedule(Phase::Outcome, now);
        state.schedule(Phase::Working, now);
        assert_eq!(
            state.pending,
            Some((Phase::Outcome, now + SUMMARY_MIN_INTERVAL))
        );
    }
}
