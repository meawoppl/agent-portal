use std::cell::RefCell;
use std::rc::Rc;

use crate::portal_client::SessionKey;
use shared::AgentType;
use wasm_bindgen::JsCast;
use web_sys::Element;
use yew::prelude::*;

const BROADCAST_WINDOW_MS: f64 = 2_400.0;
const BROADCAST_CLEAR_GRACE_MS: f64 = 200.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AgentMessageBroadcast {
    pub from_session_id: SessionKey,
    pub to_session_id: SessionKey,
    pub timestamp: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RailAxis {
    Horizontal,
    Vertical,
}

impl RailAxis {
    fn class(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct BroadcastView {
    pub from_session_id: SessionKey,
    pub to_session_id: SessionKey,
    pub timestamp: f64,
    pub start: f64,
    pub end: f64,
    pub units: BroadcastUnits,
    pub reverse: bool,
    pub agent_type: AgentType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BroadcastUnits {
    Percent,
    Pixels,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PillPosition {
    /// Center along the travel axis (x horizontal, y vertical), relative to the
    /// rail container origin — where the orb starts/ends.
    pub center: f64,
    /// Center on the CROSS axis (y horizontal, x vertical), same origin. The
    /// broadcast layer is otherwise pinned to the rail's fixed 50%, which the
    /// host-group headers push the pill row off (#1609); this lets the layer
    /// ride the pills' actual line instead.
    pub cross: f64,
}

#[derive(Clone)]
pub struct BroadcastRef(Rc<RefCell<Vec<AgentMessageBroadcast>>>);

impl BroadcastRef {
    pub fn push(&self, event: AgentMessageBroadcast) {
        let cutoff = event.timestamp - BROADCAST_WINDOW_MS;
        let mut events = self.0.borrow_mut();
        events.retain(|e| e.timestamp > cutoff);
        events.push(event);
    }

    /// True while any orb is in flight, plus a short grace so the frame that
    /// clears a finished orb is drawn at full rate too. The rail ticks at its
    /// smooth rate only while this holds.
    pub(super) fn is_animating(&self, now: f64) -> bool {
        let cutoff = now - BROADCAST_WINDOW_MS - BROADCAST_CLEAR_GRACE_MS;
        self.0.borrow().iter().any(|e| e.timestamp > cutoff)
    }

    pub(super) fn active_session_ids(
        &self,
        now: f64,
        slots: &[Vec<(SessionKey, AgentType)>],
    ) -> (Vec<SessionKey>, Vec<SessionKey>) {
        let cutoff = now - BROADCAST_WINDOW_MS;
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for event in self.0.borrow().iter().filter(|e| e.timestamp > cutoff) {
            // Group pills also light up at the endpoints of a flight. Suppress
            // the glow as well as the orb when both sessions share a pill.
            if slot_for(slots, event.from_session_id).is_some_and(|(slot, _)| {
                slots[slot].iter().any(|(id, _)| *id == event.to_session_id)
            }) {
                continue;
            }
            push_unique(&mut senders, event.from_session_id);
            push_unique(&mut receivers, event.to_session_id);
        }
        (senders, receivers)
    }

    /// Each rail slot represents one visible pill. A group routes every
    /// member through the same slot but the orb keeps the actual sender's hue.
    fn views(
        &self,
        slots: &[Vec<(SessionKey, AgentType)>],
        measured: Option<&[PillPosition]>,
        now: f64,
    ) -> Vec<BroadcastView> {
        let center = |index: usize| {
            measured.map_or_else(
                || slot_pct(index, slots.len()),
                |positions| positions[index].center,
            )
        };
        self.0
            .borrow()
            .iter()
            .filter(|e| e.timestamp > now - BROADCAST_WINDOW_MS)
            .filter_map(|event| {
                let (from, agent_type) = slot_for(slots, event.from_session_id)?;
                let (to, _) = slot_for(slots, event.to_session_id)?;
                if from == to {
                    return None;
                }
                let (start, end) = (center(from), center(to));
                Some(BroadcastView {
                    from_session_id: event.from_session_id,
                    to_session_id: event.to_session_id,
                    timestamp: event.timestamp,
                    start: start.min(end),
                    end: start.max(end),
                    units: if measured.is_some() {
                        BroadcastUnits::Pixels
                    } else {
                        BroadcastUnits::Percent
                    },
                    reverse: start > end,
                    agent_type,
                })
            })
            .collect()
    }
}

impl PartialEq for BroadcastRef {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Default for BroadcastRef {
    fn default() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }
}

pub(super) fn render_broadcasts(
    broadcasts: &BroadcastRef,
    rail_ref: &NodeRef,
    slots: &[Vec<(SessionKey, AgentType)>],
    axis: RailAxis,
    render_time: f64,
) -> Html {
    if !broadcasts.is_animating(render_time) || slots.len() < 2 {
        return html! {};
    }
    let measured = measure_rendered_positions(rail_ref, slots, axis);
    // Ride the pills' actual cross-axis line rather than the rail's fixed 50%
    // (#1609). Every pill row sits at the same cross offset (uniform group
    // header + row height), so one value positions the whole layer; the CSS
    // `top/left: 50%` stays as the fallback when we couldn't measure.
    let layer_style = match (axis, measured.as_ref().and_then(|p| p.first())) {
        (RailAxis::Horizontal, Some(p)) => format!("top: {:.2}px;", p.cross),
        (RailAxis::Vertical, Some(p)) => format!("left: {:.2}px;", p.cross),
        _ => String::new(),
    };
    let views = broadcasts.views(slots, measured.as_deref(), render_time);
    if views.is_empty() {
        return html! {};
    }

    html! {
        <div
            class={classes!("agent-broadcast-layer", axis.class())}
            style={layer_style}
            aria-hidden="true"
        >
            { for views.into_iter().map(|view| {
                let span = (view.end - view.start).max(1.0);
                let unit = view.units.css_unit();
                let style = match axis {
                    RailAxis::Horizontal => {
                        format!("left: {:.2}{unit}; width: {:.2}{unit};", view.start, span)
                    }
                    RailAxis::Vertical => {
                        format!("top: {:.2}{unit}; height: {:.2}{unit};", view.start, span)
                    }
                };
                let (s1, s2, s3) = plasma_seeds(&view);
                let style =
                    format!("{style} --pl-s1: {s1:.4}; --pl-s2: {s2:.4}; --pl-s3: {s3:.4};");
                html! {
                    <span
                        key={format!("{}-{}-{:.0}", view.from_session_id, view.to_session_id, view.timestamp)}
                        class={classes!("agent-broadcast-path", view.reverse.then_some("reverse"))}
                        {style}
                    >
                        <span class={classes!("agent-broadcast-orb", view.agent_type.as_str())}>
                            <span class="agent-broadcast-core" />
                            <span class="agent-broadcast-arc a1" />
                            <span class="agent-broadcast-arc a2" />
                            <span class="agent-broadcast-arc a3" />
                            <span class="agent-broadcast-mark" />
                        </span>
                    </span>
                }
            }) }
        </div>
    }
}

impl BroadcastUnits {
    fn css_unit(self) -> &'static str {
        match self {
            Self::Percent => "%",
            Self::Pixels => "px",
        }
    }
}

fn measure_rendered_positions(
    rail_ref: &NodeRef,
    slots: &[Vec<(SessionKey, AgentType)>],
    axis: RailAxis,
) -> Option<Vec<PillPosition>> {
    let rail = rail_ref.cast::<Element>()?;
    let container = rail.parent_element()?;
    let container_rect = container.get_bounding_client_rect();
    // Origins for both axes, same container the broadcast layer is positioned
    // against, so `center` and `cross` share the layer's coordinate space.
    let (origin, cross_origin) = match axis {
        RailAxis::Horizontal => (container_rect.left(), container_rect.top()),
        RailAxis::Vertical => (container_rect.top(), container_rect.left()),
    };

    let pills = rail.query_selector_all(".session-pill").ok()?;
    if pills.length() as usize != slots.len() {
        return None;
    }
    let mut positions = Vec::with_capacity(slots.len());
    for (index, members) in slots.iter().enumerate() {
        let pill = pills.item(index as u32)?.dyn_into::<Element>().ok()?;
        // Measurements come from the previous render. An empty group is a
        // real slot with no endpoint; validate the rest against their keys.
        if pill.get_attribute("data-session-key") != members.first().map(|(id, _)| id.to_string()) {
            return None;
        }
        let rect = pill.get_bounding_client_rect();
        let (center, cross) = match axis {
            RailAxis::Horizontal => (
                (rect.left() + rect.right()) / 2.0 - origin,
                (rect.top() + rect.bottom()) / 2.0 - cross_origin,
            ),
            RailAxis::Vertical => (
                (rect.top() + rect.bottom()) / 2.0 - origin,
                (rect.left() + rect.right()) / 2.0 - cross_origin,
            ),
        };
        positions.push(PillPosition { center, cross });
    }
    Some(positions)
}

fn slot_for(slots: &[Vec<(SessionKey, AgentType)>], key: SessionKey) -> Option<(usize, AgentType)> {
    slots.iter().enumerate().find_map(|(index, members)| {
        members
            .iter()
            .find(|(id, _)| *id == key)
            .map(|(_, agent)| (index, *agent))
    })
}

fn slot_pct(index: usize, total: usize) -> f64 {
    ((index as f64) + 0.5) / (total as f64) * 100.0
}

fn fnv1a(bytes: &[u8], mut hash: u64) -> u64 {
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Three independent `0.0..1.0` values that vary the orb's orbit geometry,
/// crackle rate and pulse (see `--pl-s1..3` in `session-rail.css`).
///
/// Derived by hashing the broadcast's identity rather than drawn at random, for
/// two reasons: the rail re-renders repeatedly during the 2.4s broadcast window
/// and random seeds would reshuffle the orbits mid-flight, and a pure function
/// of the event keeps rendering deterministic for tests.
fn plasma_seeds(view: &BroadcastView) -> (f64, f64, f64) {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    let mut hash = fnv1a(view.from_session_id.id.as_bytes(), FNV_OFFSET);
    hash = fnv1a(view.to_session_id.id.as_bytes(), hash);
    hash = fnv1a(&(view.timestamp as i64).to_le_bytes(), hash);
    // Three widely-separated bit windows so the values don't correlate.
    let unit = |bits: u64| (bits % 10_000) as f64 / 10_000.0;
    (unit(hash), unit(hash >> 21), unit(hash >> 42))
}

fn push_unique(values: &mut Vec<SessionKey>, id: SessionKey) {
    if !values.contains(&id) {
        values.push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn id(n: u128) -> SessionKey {
        SessionKey::home(Uuid::from_u128(n))
    }

    fn single_session_slots(ids: &[SessionKey]) -> Vec<Vec<(SessionKey, AgentType)>> {
        ids.iter()
            .map(|id| vec![(*id, AgentType::Claude)])
            .collect()
    }

    #[test]
    fn broadcast_view_maps_visible_sender_and_receiver_to_slots() {
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(1),
            to_session_id: id(3),
            timestamp: 1_000.0,
        });

        let view = events.views(&single_session_slots(&[id(1), id(2), id(3)]), None, 1_200.0);
        assert_eq!(view.len(), 1);
        assert!((view[0].start - 16.666).abs() < 0.01);
        assert!((view[0].end - 83.333).abs() < 0.01);
        assert_eq!(view[0].units, BroadcastUnits::Percent);
        assert!(!view[0].reverse);
    }

    #[test]
    fn broadcast_view_marks_reverse_direction() {
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(3),
            to_session_id: id(1),
            timestamp: 1_000.0,
        });

        let view = events.views(&single_session_slots(&[id(1), id(2), id(3)]), None, 1_200.0);
        assert_eq!(view.len(), 1);
        assert!(view[0].reverse);
    }

    #[test]
    fn broadcast_view_uses_sender_agent_type_for_orb_hue() {
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(2),
            to_session_id: id(1),
            timestamp: 1_000.0,
        });

        let view = events.views(
            &[
                vec![(id(1), AgentType::Claude)],
                vec![(id(3), AgentType::Claude), (id(2), AgentType::Codex)],
            ],
            None,
            1_200.0,
        );

        assert_eq!(view.len(), 1);
        assert_eq!(view[0].agent_type, AgentType::Codex);
    }

    #[test]
    fn messages_inside_a_group_have_no_glow_or_orb() {
        let slots = [
            vec![(id(1), AgentType::Claude), (id(2), AgentType::Codex)],
            vec![],
            vec![(id(3), AgentType::Muse)],
        ];
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(1),
            to_session_id: id(2),
            timestamp: 1_000.0,
        });
        assert_eq!(events.active_session_ids(1_200.0, &slots), (vec![], vec![]));
        assert!(events.views(&slots, None, 1_200.0).is_empty());

        events.push(AgentMessageBroadcast {
            from_session_id: id(3),
            to_session_id: id(2),
            timestamp: 1_100.0,
        });
        assert_eq!(
            events.active_session_ids(1_200.0, &slots),
            (vec![id(3)], vec![id(2)])
        );
        let flights = events.views(&slots, None, 1_200.0);
        assert_eq!(flights.len(), 1);
        assert!(flights[0].reverse);
        assert_eq!(flights[0].agent_type, AgentType::Muse);
        assert_eq!(flights[0].start, slot_pct(0, slots.len()));
        assert_eq!(flights[0].end, slot_pct(2, slots.len()));
    }

    fn view_at(from: SessionKey, to: SessionKey, timestamp: f64) -> BroadcastView {
        BroadcastView {
            from_session_id: from,
            to_session_id: to,
            timestamp,
            start: 0.0,
            end: 100.0,
            units: BroadcastUnits::Percent,
            reverse: false,
            agent_type: AgentType::Claude,
        }
    }

    #[test]
    fn plasma_seeds_are_stable_for_the_same_broadcast() {
        // The rail re-renders repeatedly across the 2.4s window; if the seeds
        // moved, every re-render would reshuffle the orbits mid-flight.
        let view = view_at(id(1), id(2), 1_000.0);
        assert_eq!(
            plasma_seeds(&view),
            plasma_seeds(&view_at(id(1), id(2), 1_000.0))
        );
    }

    #[test]
    fn plasma_seeds_differ_across_broadcasts() {
        let base = plasma_seeds(&view_at(id(1), id(2), 1_000.0));
        // Any component of the identity changing must reshape the animation.
        assert_ne!(base, plasma_seeds(&view_at(id(3), id(2), 1_000.0)));
        assert_ne!(base, plasma_seeds(&view_at(id(1), id(3), 1_000.0)));
        assert_ne!(base, plasma_seeds(&view_at(id(1), id(2), 2_000.0)));
    }

    #[test]
    fn plasma_seeds_are_unit_range_and_uncorrelated() {
        // Out-of-range values would push tilts and durations somewhere the CSS
        // never anticipated (a negative duration silently disables an orbit).
        let mut all_equal = true;
        for n in 0..64u128 {
            let (s1, s2, s3) = plasma_seeds(&view_at(id(n), id(n + 1), n as f64 * 37.0));
            for v in [s1, s2, s3] {
                assert!((0.0..1.0).contains(&v), "seed {v} out of range");
            }
            if s1 != s2 || s2 != s3 {
                all_equal = false;
            }
        }
        assert!(!all_equal, "the three seeds should not track each other");
    }

    #[test]
    fn broadcast_view_uses_measured_pill_centers_when_available() {
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(3),
            to_session_id: id(1),
            timestamp: 1_000.0,
        });

        let view = events.views(
            &[
                vec![(id(1), AgentType::Claude)],
                vec![(id(2), AgentType::Codex)],
                vec![(id(3), AgentType::Codex)],
            ],
            Some(&[
                PillPosition {
                    center: 120.0,
                    cross: 17.0,
                },
                PillPosition {
                    center: 310.0,
                    cross: 17.0,
                },
                PillPosition {
                    center: 575.0,
                    cross: 17.0,
                },
            ]),
            1_200.0,
        );

        assert_eq!(view.len(), 1);
        assert_eq!(view[0].start, 120.0);
        assert_eq!(view[0].end, 575.0);
        assert_eq!(view[0].units, BroadcastUnits::Pixels);
        assert!(view[0].reverse);
        assert_eq!(view[0].agent_type, AgentType::Codex);
    }

    #[test]
    fn broadcast_view_omits_events_when_sender_is_not_rendered() {
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(9),
            to_session_id: id(1),
            timestamp: 1_000.0,
        });

        assert!(events
            .views(&single_session_slots(&[id(1), id(2)]), None, 1_200.0)
            .is_empty());
    }

    #[test]
    fn active_session_ids_expires_old_events() {
        let events = BroadcastRef::default();
        events.push(AgentMessageBroadcast {
            from_session_id: id(1),
            to_session_id: id(2),
            timestamp: 1_000.0,
        });

        let (senders, receivers) = events.active_session_ids(1_100.0, &[]);
        assert_eq!(senders, vec![id(1)]);
        assert_eq!(receivers, vec![id(2)]);

        let (senders, receivers) = events.active_session_ids(4_000.0, &[]);
        assert!(senders.is_empty());
        assert!(receivers.is_empty());
    }
}
