//! Live port-forward registries and per-session diagnostics.
use super::{
    DataPlaneMap, ForwardError, ForwardFailureLog, ForwardHealth, ForwardStatusFields, SessionId,
    TunnelStreamMap,
};
use dashmap::DashMap;
use std::sync::Arc;
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Clone, Default)]
pub struct ForwardPlane {
    /// Pending `ForwardOpen` → `ForwardStatus` round-trips, keyed by
    /// `(session_id, port)` — the reply frame carries no request id.
    pending_forward_status: Arc<DashMap<(SessionId, u16), oneshot::Sender<ForwardStatusFields>>>,
    /// Last reported forward-port health, keyed by `(session, port)` — NOT
    /// per-session, so a stale in-flight status for a just-replaced port can
    /// never clobber the current port's verdict (codex review on #1257).
    /// Fed by the proxy's background probe; drives the forward chip's
    /// green/red tint and app-name tooltip (docs/PORT_FORWARDING.md).
    /// In-memory only — unknown after a backend restart until the next
    /// probe report.
    forward_health: Arc<DashMap<(SessionId, u16), ForwardHealth>>,
    /// Recent forward-routing failures per session (newest first, capped),
    /// surfaced back to the owning agent via `GET …/forwards` so a failure the
    /// browser hit is visible to the agent that caused it instead of debugging
    /// blind (docs/PORT_FORWARDING.md, #1476). In-memory only.
    forward_failures: Arc<DashMap<SessionId, ForwardFailureLog>>,
    /// Live backend tunnel streams (docs/PORT_FORWARDING.md), keyed by
    /// stream id; the reverse proxy opens them, proxy sockets feed them.
    pub(super) tunnel_streams: TunnelStreamMap,
    /// Dedicated binary data-plane sockets for port forwarding, keyed by
    /// session key and tagged with the control connection's generation
    /// (#1506, see `data_plane.rs`). Optional state: absence simply means
    /// tunnel bytes take the JSON-over-control-socket path.
    pub(super) data_planes: DataPlaneMap,
}
/// How many recent forward failures to retain per session for the
/// agent-visible readout (#1476). Small — the goal is "what just went wrong",
/// not an audit log.
const MAX_FORWARD_FAILURES: usize = 10;

impl ForwardPlane {
    pub(super) fn forget_session(&self, session_id: Uuid) {
        if let Some((_, plane)) = self.data_planes.remove(&session_id) {
            plane.cancel.cancel();
        }
        self.pending_forward_status
            .retain(|(id, _), _| id.as_uuid() != session_id);
        self.forget_forward_health_for_session(session_id);
        self.forward_failures.remove(&session_id);
    }

    /// Record a forward-routing failure for `session_id` so the owning agent
    /// can see it on its next `GET …/forwards` poll (docs/PORT_FORWARDING.md,
    /// #1476). Newest first, capped at [`MAX_FORWARD_FAILURES`].
    pub fn record_forward_failure(&self, session_id: Uuid, port: u16, err: ForwardError) {
        let now = super::liveness::epoch_secs() as i64;
        let mut entry = self.forward_failures.entry(session_id.into()).or_default();
        entry.push_front((now, err, port));
        entry.truncate(MAX_FORWARD_FAILURES);
    }

    /// The recent forward failures for `session_id`, newest first — `(epoch
    /// secs, error, port)`. Empty when there have been none since startup.
    pub fn recent_forward_failures(&self, session_id: Uuid) -> Vec<(i64, ForwardError, u16)> {
        self.forward_failures
            .get(&session_id)
            .map(|e| e.value().iter().copied().collect())
            .unwrap_or_default()
    }

    /// Drop the recorded failures for a session (e.g. on a fresh successful
    /// registration) so a stale error doesn't linger in the agent readout.
    pub fn clear_forward_failures(&self, session_id: Uuid) {
        self.forward_failures.remove(&session_id);
    }
}

impl ForwardPlane {
    /// Register a pending `ForwardOpen` → `ForwardStatus` round-trip for
    /// `(session, port)`; the receiver resolves when the proxy replies. A
    /// second registration for the same key replaces (and thereby cancels)
    /// the first.
    pub fn register_forward_status(
        &self,
        session_id: Uuid,
        port: u16,
    ) -> oneshot::Receiver<ForwardStatusFields> {
        let (tx, rx) = oneshot::channel();
        self.pending_forward_status
            .insert((session_id.into(), port), tx);
        rx
    }

    /// Drop a pending forward-status wait without resolving (send failure or
    /// timeout).
    pub fn cancel_forward_status(&self, session_id: Uuid, port: u16) {
        self.pending_forward_status
            .remove(&(session_id.into(), port));
    }

    /// Record a probe verdict for `(session, port)`. Returns `true` when the
    /// `listening` bit *changed* — the caller broadcasts `ForwardsChanged` so
    /// chips refetch and re-tint. The process name is stored for the tooltip
    /// but does NOT by itself count as a change: its best-effort resolution
    /// flickers, and re-broadcasting on every flicker was needless churn.
    pub fn update_forward_health(
        &self,
        session_id: Uuid,
        port: u16,
        listening: bool,
        process: Option<String>,
    ) -> bool {
        let prev = self.forward_health.insert(
            (session_id.into(), port),
            ForwardHealth { listening, process },
        );
        prev.map(|p| p.listening) != Some(listening)
    }

    /// Record the *actual* reachability observed while routing a real request
    /// (a tunnel stream opened, or was refused because nothing was listening).
    /// This is the ground-truth signal that keeps the chip honest between
    /// 10s background probes; it preserves any process name already resolved
    /// by the probe. Returns `true` when `listening` changed.
    pub fn note_forward_reachability(&self, session_id: Uuid, port: u16, listening: bool) -> bool {
        use dashmap::mapref::entry::Entry;
        match self.forward_health.entry((session_id.into(), port)) {
            Entry::Occupied(mut e) => {
                let changed = e.get().listening != listening;
                e.get_mut().listening = listening;
                changed
            }
            Entry::Vacant(e) => {
                e.insert(ForwardHealth {
                    listening,
                    process: None,
                });
                true
            }
        }
    }

    /// The last reported health for `(session, port)`, if the proxy has
    /// probed it since it (re)connected.
    pub fn forward_health(&self, session_id: Uuid, port: u16) -> Option<ForwardHealth> {
        self.forward_health
            .get(&(session_id.into(), port))
            .map(|entry| entry.clone())
    }

    /// Drop a cached verdict — called when a forward is revoked or re-pointed
    /// so the abandoned port's entry doesn't linger.
    pub fn forget_forward_health(&self, session_id: Uuid, port: u16) {
        self.forward_health.remove(&(session_id.into(), port));
    }

    /// Drop every cached verdict for `session_id` — called on proxy
    /// disconnect, when no tunnel path exists and any verdict is stale (the
    /// chip must fall back to neutral). Returns how many entries were removed
    /// so the caller can broadcast `ForwardsChanged` only when something
    /// actually changed.
    pub fn forget_forward_health_for_session(&self, session_id: Uuid) -> usize {
        let mut removed = 0;
        self.forward_health.retain(|(sid, _), _| {
            let keep = sid.as_uuid() != session_id;
            if !keep {
                removed += 1;
            }
            keep
        });
        removed
    }

    /// Deliver a proxy's `ForwardStatus` to the waiting handler. Returns
    /// `false` if nothing was waiting (replayed `ForwardOpen`s after a
    /// reconnect get unsolicited replies — that's fine).
    pub fn complete_forward_status(&self, session_id: Uuid, status: ForwardStatusFields) -> bool {
        if let Some((_, tx)) = self
            .pending_forward_status
            .remove(&(session_id.into(), status.port))
        {
            let _ = tx.send(status);
            true
        } else {
            false
        }
    }
}
#[cfg(test)]
mod tests {
    use super::{ForwardHealth, ForwardPlane};
    use uuid::Uuid;

    #[test]
    fn deletion_releases_only_the_deleted_sessions_waiters() {
        let plane = ForwardPlane::default();
        let deleted = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut cancelled = plane.register_forward_status(deleted, 8080);
        let mut pending = plane.register_forward_status(other, 8080);
        plane.forget_session(deleted);
        use tokio::sync::oneshot::error::TryRecvError;
        assert!(matches!(cancelled.try_recv(), Err(TryRecvError::Closed)));
        assert!(matches!(pending.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn stale_old_port_status_cannot_clobber_current_port_health() {
        // Regression (codex review on #1257): health is keyed by
        // (session, port), so a late status for a just-replaced port must
        // not erase the live port's verdict.
        let mgr = ForwardPlane::default();
        let session = Uuid::new_v4();
        let py = || Some("python3".to_string());
        let health =
            |listening: bool, process: Option<String>| Some(ForwardHealth { listening, process });

        assert!(mgr.update_forward_health(session, 9000, true, py()));
        // Stale frame for the old port arrives late.
        assert!(mgr.update_forward_health(session, 8000, false, None));
        // The live port's verdict is untouched.
        assert_eq!(mgr.forward_health(session, 9000), health(true, py()));
        assert_eq!(mgr.forward_health(session, 8000), health(false, None));

        // Change-detection keys on `listening` only: the same listening bit is
        // not a change even if the best-effort process name flickers
        // (de-noised); a listening flip is.
        assert!(!mgr.update_forward_health(session, 9000, true, py()));
        assert!(!mgr.update_forward_health(session, 9000, true, Some("vite".to_string())));
        assert!(mgr.update_forward_health(session, 9000, false, None));

        // Forgetting drops only the named pair.
        mgr.forget_forward_health(session, 8000);
        assert_eq!(mgr.forward_health(session, 8000), None);
        assert_eq!(mgr.forward_health(session, 9000), health(false, None));
    }

    #[test]
    fn proxy_disconnect_clears_only_that_sessions_health() {
        // Regression (codex re-review on #1257): a disconnected proxy has no
        // tunnel path, so its cached verdicts must clear (chip → neutral)
        // without touching other sessions'.
        let mgr = ForwardPlane::default();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());

        mgr.update_forward_health(a, 8000, true, None);
        mgr.update_forward_health(a, 9000, true, None);
        mgr.update_forward_health(b, 8000, true, None);

        assert_eq!(mgr.forget_forward_health_for_session(a), 2);
        assert_eq!(mgr.forward_health(a, 8000), None);
        assert_eq!(mgr.forward_health(a, 9000), None);
        assert_eq!(
            mgr.forward_health(b, 8000),
            Some(ForwardHealth {
                listening: true,
                process: None
            })
        );
        // Nothing left for `a` → nothing removed → caller skips the broadcast.
        assert_eq!(mgr.forget_forward_health_for_session(a), 0);
    }

    #[test]
    fn routing_feedback_flips_listening_but_keeps_process_name() {
        // Real request outcomes keep the chip honest between probes, without
        // clobbering the process name the probe resolved.
        let mgr = ForwardPlane::default();
        let session = Uuid::new_v4();

        // Probe resolved a listener + name.
        assert!(mgr.update_forward_health(session, 3000, true, Some("vite".to_string())));
        // A request confirms it's still up: no change, name preserved.
        assert!(!mgr.note_forward_reachability(session, 3000, true));
        assert_eq!(
            mgr.forward_health(session, 3000),
            Some(ForwardHealth {
                listening: true,
                process: Some("vite".to_string())
            })
        );
        // A request finds it down: change reported, name preserved for the
        // tooltip until the next probe refreshes it.
        assert!(mgr.note_forward_reachability(session, 3000, false));
        assert_eq!(
            mgr.forward_health(session, 3000),
            Some(ForwardHealth {
                listening: false,
                process: Some("vite".to_string())
            })
        );

        // First observation for an unprobed port seeds a nameless verdict.
        assert!(mgr.note_forward_reachability(session, 4000, true));
        assert_eq!(
            mgr.forward_health(session, 4000),
            Some(ForwardHealth {
                listening: true,
                process: None
            })
        );
    }
}
