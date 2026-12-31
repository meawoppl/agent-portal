//! Account-scoped attention does not subscribe to background transcripts.
//!
//! A connection whose user socket pushes `ServerToClient::SessionAttention`
//! snapshots is never polled; its newest snapshot is applied whenever the page
//! is visible. A connection without one (an older server, or a socket that is
//! down) falls back to polling `GET /api/session-attention`. A poll answer that
//! lands after the first snapshot is dropped, so it cannot overwrite newer
//! pushed state.
use super::PortalSession;
use crate::{
    portal_client::{ConnId, PortalClient, SessionKey},
    utils::On401,
};
use gloo::{events::EventListener, timers::callback::Interval};
use shared::api::{SessionAttention, SessionAttentionResponse, UpdateSessionAttention};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

#[derive(Clone, Default, PartialEq)]
struct AttentionState {
    rows: HashMap<SessionKey, SessionAttention>,
    loaded: HashSet<ConnId>,
    unavailable: HashSet<ConnId>,
    toast: Option<SessionKey>,
    mutation_failed: bool,
    /// The reply each session was last confirmed read at. A snapshot taken
    /// before the receipt still says unread, and a pushed snapshot is
    /// re-applied on every tick until the next push, so without this a missed
    /// push turned the session red again as soon as the user left it.
    seen: HashMap<SessionKey, uuid::Uuid>,
}
enum Action {
    Received(ConnId, Vec<SessionAttention>),
    Failed(ConnId),
    Dismiss,
    Updated(bool),
    /// The server accepted a read receipt for this reply.
    Seen(SessionKey, uuid::Uuid),
}
impl Reducible for AttentionState {
    type Action = Action;
    fn reduce(self: Rc<Self>, action: Action) -> Rc<Self> {
        let mut next = (*self).clone();
        match action {
            Action::Dismiss => next.toast = None,
            Action::Updated(success) => next.mutation_failed = !success,
            Action::Seen(key, reply_id) => {
                next.seen.insert(key, reply_id);
                apply_seen(&mut next);
            }
            Action::Failed(conn) => {
                next.unavailable.insert(conn);
            }
            Action::Received(conn, rows) => {
                for row in &rows {
                    let key = SessionKey {
                        conn,
                        id: row.session_id,
                    };
                    if self.loaded.contains(&conn)
                        && row.ready()
                        && !row.muted
                        && self.rows.get(&key).is_none_or(|old| {
                            old.reply_id != row.reply_id
                                || (!old.needs_approval && row.needs_approval)
                        })
                    {
                        next.toast = Some(key);
                    }
                }
                next.rows.retain(|key, _| key.conn != conn);
                next.rows.extend(rows.into_iter().map(|row| {
                    (
                        SessionKey {
                            conn,
                            id: row.session_id,
                        },
                        row,
                    )
                }));
                apply_seen(&mut next);
                next.loaded.insert(conn);
                next.unavailable.remove(&conn);
                if next
                    .toast
                    .is_some_and(|key| !next.rows.get(&key).is_some_and(SessionAttention::ready))
                {
                    next.toast = None;
                }
            }
        }
        next.into()
    }
}
/// Mark rows read when their current reply was confirmed read. A newer reply
/// has a different id and stays unread.
fn apply_seen(state: &mut AttentionState) {
    for (key, row) in state.rows.iter_mut() {
        if row.unread && row.reply_id.is_some() && row.reply_id == state.seen.get(key).copied() {
            row.unread = false;
        }
    }
    if state
        .toast
        .is_some_and(|key| !state.rows.get(&key).is_some_and(SessionAttention::ready))
    {
        state.toast = None;
    }
}

pub(super) struct Attention {
    pub rows: HashMap<SessionKey, SessionAttention>,
    pub unavailable: bool,
    pub mutation_failed: bool,
    pub toast: Option<SessionKey>,
    pub dismiss: Callback<()>,
    pub mute: Callback<(SessionKey, bool)>,
    pub mark_read: Callback<(SessionKey, uuid::Uuid)>,
}

/// How long after the last keypress, click, touch or scroll this device still
/// counts as in use. While any of the user's devices is in use, pushes are
/// held (see `push_suppressed`), because that device shows replies itself.
const ACTIVE_WINDOW_MS: f64 = 3.0 * 60.0 * 1000.0;

/// Interaction events that mark the device as in use.
const INPUT_EVENTS: [&str; 4] = ["keydown", "pointerdown", "wheel", "touchstart"];

/// What one tick reports for the focused session. Presence (which holds
/// pushes) follows recent use; seeing a reply (which clears unread) follows
/// what is on screen. They are decided separately so someone watching a long
/// turn without touching anything still has its replies marked read, while a
/// tab nobody uses stops holding pushes.
#[derive(Debug, PartialEq, Eq)]
struct TickReport {
    /// Renew the presence lease.
    present: bool,
    /// Acknowledge the reply rendered at the bottom of the transcript.
    seen: bool,
}

fn tick_report(active: bool, at_reply: bool) -> Option<TickReport> {
    (active || at_reply).then_some(TickReport {
        present: active,
        seen: at_reply,
    })
}

fn visible() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .is_some_and(|d| !d.hidden() && d.has_focus().unwrap_or(false))
}
async fn update(portal: &PortalClient, key: SessionKey, request: &UpdateSessionAttention) -> bool {
    let Ok(request) = portal
        .post(&format!("/api/sessions/{}/attention", key.id))
        .json(request)
    else {
        return false;
    };
    request.send().await.is_ok_and(|response| response.ok())
}

#[hook]
pub(super) fn use_attention(
    portals: Vec<PortalClient>,
    sessions: Vec<PortalSession>,
    focused: Option<SessionKey>,
) -> Attention {
    let state = use_reducer_eq(AttentionState::default);
    let client_id = use_state(uuid::Uuid::new_v4);
    // Mutable snapshots keep long-lived timers from reading mount-time props.
    let latest = use_mut_ref(|| (sessions.clone(), focused));
    *latest.borrow_mut() = (sessions.clone(), focused);
    let pushed = crate::hooks::use_client_websocket().session_attention;
    let latest_pushed = use_mut_ref(HashMap::new);
    *latest_pushed.borrow_mut() = pushed.clone();
    {
        let state = state.clone();
        use_effect_with(pushed, move |pushed| {
            if visible() {
                for (conn, rows) in pushed {
                    state.dispatch(Action::Received(*conn, (**rows).clone()));
                }
            }
        });
    }
    {
        let state = state.clone();
        let latest = latest.clone();
        let client_id = *client_id;
        let latest_pushed = latest_pushed.clone();
        use_effect_with(portals.clone(), move |portals| {
            let cancelled = Rc::new(Cell::new(false));
            let busy = Rc::new(RefCell::new(HashSet::new()));
            let previous_view = Rc::new(RefCell::new(None::<(PortalClient, SessionKey)>));
            // Loading or returning to the page is itself use.
            let last_input = Rc::new(Cell::new(js_sys::Date::now()));
            let refresh = Rc::new({
                let portals = portals.clone();
                let cancelled = cancelled.clone();
                let last_input = last_input.clone();
                move || {
                    if cancelled.get() {
                        return;
                    }
                    let focused = latest.borrow().1;
                    let session = latest
                        .borrow()
                        .0
                        .iter()
                        .find(|s| Some(s.key) == focused)
                        .cloned();
                    let doc = web_sys::window().and_then(|w| w.document());
                    let element = doc.as_ref().and_then(|d| {
                        d.query_selector(".session-view-wrapper.focused .session-view-messages")
                            .ok()
                            .flatten()
                    });
                    // Presence: the device is in use. A seen reply: the
                    // conversation is on screen, unobstructed and scrolled to
                    // its end, however long since the last input.
                    let active =
                        visible() && js_sys::Date::now() - last_input.get() < ACTIVE_WINDOW_MS;
                    let at_reply = visible()
                        && !crate::hooks::modal_overlay_open()
                        && element.as_ref().is_some_and(|e| {
                            e.client_height() > 0
                                && e.scroll_height() - e.scroll_top() - e.client_height() < 50
                        });
                    let report = session
                        .filter(|s| s.portal.can_write())
                        .zip(tick_report(active, at_reply));
                    let new_key = report
                        .as_ref()
                        .filter(|(_, report)| report.present)
                        .map(|(s, _)| s.key);
                    let old = previous_view.borrow().clone();
                    if let Some((portal, key)) = old.filter(|(_, key)| Some(*key) != new_key) {
                        let cancelled = cancelled.clone();
                        spawn_local(async move {
                            if cancelled.get() {
                                return;
                            }
                            update(
                                &portal,
                                key,
                                &UpdateSessionAttention {
                                    client_id,
                                    viewing: false,
                                    seen_reply_id: None,
                                    muted: None,
                                },
                            )
                            .await;
                        });
                        *previous_view.borrow_mut() = None;
                    }
                    if let Some((session, report)) = report {
                        if report.present {
                            *previous_view.borrow_mut() =
                                Some((session.portal.clone(), session.key));
                        }
                        let seen_reply_id = element
                            .filter(|_| report.seen)
                            .and_then(|e| e.get_attribute("data-rendered-reply"))
                            .and_then(|id| id.parse().ok());
                        let cancelled = cancelled.clone();
                        let state = state.clone();
                        spawn_local(async move {
                            if cancelled.get() {
                                return;
                            }
                            let accepted = update(
                                &session.portal,
                                session.key,
                                &UpdateSessionAttention {
                                    client_id,
                                    viewing: report.present,
                                    seen_reply_id,
                                    muted: None,
                                },
                            )
                            .await;
                            if let Some(reply_id) = seen_reply_id.filter(|_| accepted) {
                                state.dispatch(Action::Seen(session.key, reply_id));
                            }
                        });
                    }
                    if !visible() {
                        return;
                    }
                    for portal in portals.clone() {
                        // A hidden page defers pushed snapshots; apply the
                        // newest one now that it is visible.
                        if let Some(rows) = latest_pushed.borrow().get(&portal.conn()) {
                            state.dispatch(Action::Received(portal.conn(), (**rows).clone()));
                            continue;
                        }
                        if !busy.borrow_mut().insert(portal.conn()) {
                            continue;
                        }
                        let (state, busy, cancelled, latest_pushed) = (
                            state.clone(),
                            busy.clone(),
                            cancelled.clone(),
                            latest_pushed.clone(),
                        );
                        spawn_local(async move {
                            if cancelled.get() {
                                busy.borrow_mut().remove(&portal.conn());
                                return;
                            }
                            let result = portal
                                .fetch_json::<SessionAttentionResponse>(
                                    "/api/session-attention",
                                    On401::Ignore,
                                )
                                .await;
                            busy.borrow_mut().remove(&portal.conn());
                            // A snapshot pushed while this poll was in flight
                            // may be newer than its answer.
                            if cancelled.get()
                                || latest_pushed.borrow().contains_key(&portal.conn())
                            {
                                return;
                            }
                            state.dispatch(match result {
                                Ok(data) => Action::Received(portal.conn(), data.sessions),
                                Err(_) => Action::Failed(portal.conn()),
                            });
                        });
                    }
                }
            });
            refresh();
            let timer = Interval::new(3_000, {
                let refresh = refresh.clone();
                move || refresh()
            });
            let visibility = web_sys::window().and_then(|w| w.document()).map(|d| {
                EventListener::new(&d, "visibilitychange", {
                    let refresh = refresh.clone();
                    move |_| refresh()
                })
            });
            let focus = web_sys::window().map(|w| {
                EventListener::new(&w, "focus", {
                    let refresh = refresh.clone();
                    move |_| refresh()
                })
            });
            let blur = web_sys::window().map(|w| {
                EventListener::new(&w, "blur", {
                    let refresh = refresh.clone();
                    move |_| refresh()
                })
            });
            // WebKit can throw synchronously if a queued fetch starts after
            // pagehide. Stop queued work too; leases expire after a closed tab.
            let pagehide = web_sys::window().map(|w| {
                EventListener::new(&w, "pagehide", {
                    let cancelled = cancelled.clone();
                    move |_| cancelled.set(true)
                })
            });
            let inputs: Vec<EventListener> = web_sys::window()
                .map(|w| {
                    INPUT_EVENTS
                        .iter()
                        .map(|event| {
                            let last_input = last_input.clone();
                            EventListener::new(&w, *event, move |_| {
                                last_input.set(js_sys::Date::now())
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let pageshow = web_sys::window().map(|w| {
                EventListener::new(&w, "pageshow", {
                    let cancelled = cancelled.clone();
                    move |_| {
                        cancelled.set(false);
                        last_input.set(js_sys::Date::now());
                        refresh();
                    }
                })
            });
            move || {
                cancelled.set(true);
                drop((timer, visibility, focus, blur, pagehide, pageshow, inputs));
            }
        });
    }
    let mutate = {
        let state = state.clone();
        let sessions = sessions.clone();
        Callback::from(
            move |(key, request): (SessionKey, UpdateSessionAttention)| {
                if let Some(s) = sessions
                    .iter()
                    .find(|s| s.key == key && s.portal.can_write())
                    .cloned()
                {
                    let state = state.clone();
                    spawn_local(async move {
                        let success = update(&s.portal, key, &request).await;
                        state.dispatch(Action::Updated(success));
                        if let Some(reply_id) = request.seen_reply_id.filter(|_| success) {
                            state.dispatch(Action::Seen(key, reply_id));
                        }
                    });
                }
            },
        )
    };
    use_effect_with(state.toast, |toast| {
        if toast.is_some() {
            crate::notification_sound::play();
        }
        || ()
    });
    let current: HashSet<_> = portals.iter().map(PortalClient::conn).collect();
    Attention {
        rows: state
            .rows
            .iter()
            .filter(|(k, _)| current.contains(&k.conn))
            .map(|(k, v)| (*k, v.clone()))
            .collect(),
        unavailable: current.iter().any(|c| state.unavailable.contains(c)),
        mutation_failed: state.mutation_failed,
        toast: state.toast.filter(|k| current.contains(&k.conn)),
        dismiss: {
            let state = state.clone();
            Callback::from(move |_| state.dispatch(Action::Dismiss))
        },
        mute: {
            let client_id = *client_id;
            mutate.reform(move |(key, muted)| {
                (
                    key,
                    UpdateSessionAttention {
                        client_id,
                        viewing: false,
                        seen_reply_id: None,
                        muted: Some(muted),
                    },
                )
            })
        },
        mark_read: {
            let client_id = *client_id;
            // Explicit acknowledgments also work after transcript retention. Keep
            // the displayed reply ID so a delayed click cannot consume a newer one.
            mutate.reform(move |(key, reply_id)| {
                (
                    key,
                    UpdateSessionAttention {
                        client_id,
                        viewing: false,
                        seen_reply_id: Some(reply_id),
                        muted: None,
                    },
                )
            })
        },
    }
}

#[cfg(test)]
mod tick_tests {
    use super::{tick_report, TickReport};

    #[test]
    fn presence_follows_use_and_receipts_follow_the_screen() {
        // In use, at the latest reply: hold pushes and acknowledge it.
        assert_eq!(
            tick_report(true, true),
            Some(TickReport {
                present: true,
                seen: true
            })
        );
        // In use but scrolled up or behind a dialog: hold pushes only.
        assert_eq!(
            tick_report(true, false),
            Some(TickReport {
                present: true,
                seen: false
            })
        );
        // Watching a long turn without input: no longer holds pushes, but
        // replies rendered on screen are still marked read.
        assert_eq!(
            tick_report(false, true),
            Some(TickReport {
                present: false,
                seen: true
            })
        );
        assert_eq!(tick_report(false, false), None);
    }
}

#[cfg(test)]
mod seen_tests {
    use super::{apply_seen, AttentionState};
    use crate::portal_client::{ConnId, SessionKey};
    use shared::api::SessionAttention;

    fn row(session_id: uuid::Uuid, reply: u128) -> SessionAttention {
        SessionAttention {
            session_id,
            reply_id: Some(uuid::Uuid::from_u128(reply)),
            reply_at: None,
            preview: String::new(),
            unread: true,
            needs_approval: false,
            working: false,
            connected: true,
            muted: false,
        }
    }

    #[test]
    fn a_confirmed_reply_stays_read_but_a_newer_one_does_not() {
        let id = uuid::Uuid::from_u128(7);
        let key = SessionKey {
            conn: ConnId::HOME,
            id,
        };
        let mut state = AttentionState::default();
        state.seen.insert(key, uuid::Uuid::from_u128(1));
        // A stale snapshot taken before the receipt still says unread.
        state.rows.insert(key, row(id, 1));
        apply_seen(&mut state);
        assert!(!state.rows[&key].unread);
        // A newer reply has a different id and stays unread.
        state.rows.insert(key, row(id, 2));
        apply_seen(&mut state);
        assert!(state.rows[&key].unread);
    }
}
