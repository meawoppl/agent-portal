//! One-click session close that survives a shared worker's shutdown.
//!
//! `DELETE /api/sessions/{id}` answers 204 once the session is gone, but a
//! session running on a shared computer answers 202 while the machine stops
//! its worker. The close is then recorded and finishes on its own; this hook
//! shows "Closing…" and re-issues only that session's DELETE until it
//! reports done, so the user never has to click Close twice. Any other
//! status (a 409 from an archive outage, say) is shown as the server worded
//! it rather than swallowed.

use super::types::PortalSession;
use crate::portal_client::{PortalClient, SessionKey};
use crate::utils;
use gloo::timers::future::TimeoutFuture;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

/// Delay before each repeat of a pending close; the last one repeats.
const RETRY_DELAYS_MS: [u32; 4] = [1_000, 2_000, 4_000, 8_000];
/// Repeats before the banner says the machine is slow and offers Retry.
const MAX_ATTEMPTS: usize = 75;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CloseStatus {
    Closing,
    Slow,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PendingClose {
    pub portal: PortalClient,
    pub name: String,
    pub status: CloseStatus,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct CloseState(pub BTreeMap<SessionKey, PendingClose>);

pub(super) enum CloseAction {
    Set(SessionKey, Box<PendingClose>),
    Clear(SessionKey),
}

impl Reducible for CloseState {
    type Action = CloseAction;

    fn reduce(self: Rc<Self>, action: CloseAction) -> Rc<Self> {
        let mut map = self.0.clone();
        match action {
            CloseAction::Set(key, pending) => {
                map.insert(key, *pending);
            }
            CloseAction::Clear(key) => {
                map.remove(&key);
            }
        }
        Rc::new(Self(map))
    }
}

/// What one DELETE response means for the close in flight.
#[derive(Debug, PartialEq)]
enum Outcome {
    Done,
    Pending,
    Failed,
}

fn outcome(status: u16) -> Outcome {
    match status {
        200 | 204 | 404 => Outcome::Done,
        202 => Outcome::Pending,
        _ => Outcome::Failed,
    }
}

fn retry_delay(attempt: usize) -> u32 {
    RETRY_DELAYS_MS[attempt.min(RETRY_DELAYS_MS.len() - 1)]
}

#[derive(Clone)]
pub(super) struct SessionClose {
    pub on_delete: Callback<SessionKey>,
    pub banner: Html,
}

#[hook]
pub(super) fn use_session_close(
    sessions: Vec<PortalSession>,
    refresh: Callback<()>,
) -> SessionClose {
    let state = use_reducer(CloseState::default);
    // Keys with a request loop running, so a second click (or Retry) never
    // starts a parallel loop for the same session.
    let in_flight = use_mut_ref(HashSet::<SessionKey>::new);
    // Leaving the dashboard ends the polling. The close itself is recorded
    // server-side and finishes when the computer acknowledges; the session
    // is simply gone (or still closing) when the dashboard is next opened.
    let mounted = use_mut_ref(|| true);
    {
        let mounted = mounted.clone();
        use_effect_with((), move |_| {
            *mounted.borrow_mut() = true;
            move || *mounted.borrow_mut() = false
        });
    }

    // The acknowledgement usually reaches the session list (via its live
    // refresh) before the next retry; drop the notice as soon as it does.
    {
        let dispatch = state.dispatcher();
        let closing: BTreeSet<SessionKey> = state
            .0
            .iter()
            .filter(|(_, pending)| !matches!(pending.status, CloseStatus::Failed(_)))
            .map(|(key, _)| *key)
            .collect();
        let present: BTreeSet<SessionKey> = sessions.iter().map(|s| s.key).collect();
        use_effect_with((closing, present), move |(closing, present)| {
            for key in closing.difference(present) {
                dispatch.dispatch(CloseAction::Clear(*key));
            }
            || ()
        });
    }

    let start: Rc<dyn Fn(SessionKey, PortalClient, String)> = {
        let dispatch = state.dispatcher();
        let in_flight = in_flight.clone();
        let mounted = mounted.clone();
        let refresh = refresh.clone();
        Rc::new(move |key, portal, name| {
            if !in_flight.borrow_mut().insert(key) {
                return;
            }
            spawn_local(run_close(
                Close { key, portal, name },
                dispatch.clone(),
                Loops {
                    in_flight: in_flight.clone(),
                    mounted: mounted.clone(),
                },
                refresh.clone(),
            ));
        })
    };

    let on_delete = {
        let start = start.clone();
        Callback::from(move |key: SessionKey| {
            let Some(session) = sessions.iter().find(|s| s.key == key) else {
                return;
            };
            start(
                key,
                session.portal.clone(),
                session.info.session_name.clone(),
            );
        })
    };

    let banner = if state.0.is_empty() {
        html! {}
    } else {
        html! {
            <div class="session-close-notices">
                { for state.0.iter().map(|(key, pending)| {
                    render_notice(*key, pending, &state.dispatcher(), &start)
                }) }
            </div>
        }
    };

    SessionClose { on_delete, banner }
}

fn render_notice(
    key: SessionKey,
    pending: &PendingClose,
    dispatch: &UseReducerDispatcher<CloseState>,
    start: &Rc<dyn Fn(SessionKey, PortalClient, String)>,
) -> Html {
    let dismiss = {
        let dispatch = dispatch.clone();
        Callback::from(move |_: MouseEvent| dispatch.dispatch(CloseAction::Clear(key)))
    };
    let name = pending.name.clone();
    match &pending.status {
        CloseStatus::Closing => html! {
            <div class="session-close-notice" role="status">
                { format!("Closing {name}… waiting for its computer to stop the session.") }
            </div>
        },
        CloseStatus::Slow => {
            let retry = {
                let start = start.clone();
                let portal = pending.portal.clone();
                let name = name.clone();
                Callback::from(move |_: MouseEvent| start(key, portal.clone(), name.clone()))
            };
            html! {
                <div class="session-close-notice slow" role="status">
                    <span>{ format!(
                        "Closing {name} is taking longer than usual. The close is recorded \
                         and finishes when its computer reports back."
                    ) }</span>
                    <button onclick={retry}>{ "Check again" }</button>
                    <button onclick={dismiss}>{ "Hide" }</button>
                </div>
            }
        }
        CloseStatus::Failed(message) => html! {
            <div class="session-close-notice failed" role="alert">
                <span>{ format!("Couldn't close {name}: {message}") }</span>
                <button onclick={dismiss}>{ "Dismiss" }</button>
            </div>
        },
    }
}

/// The session being closed.
struct Close {
    key: SessionKey,
    portal: PortalClient,
    name: String,
}

/// Bookkeeping shared by every close loop of one mounted dashboard.
struct Loops {
    in_flight: Rc<RefCell<HashSet<SessionKey>>>,
    mounted: Rc<RefCell<bool>>,
}

async fn run_close(
    close: Close,
    dispatch: UseReducerDispatcher<CloseState>,
    loops: Loops,
    refresh: Callback<()>,
) {
    let Close { key, portal, name } = close;
    let set = |status| {
        let pending = PendingClose {
            portal: portal.clone(),
            name: name.clone(),
            status,
        };
        dispatch.dispatch(CloseAction::Set(key, Box::new(pending)));
    };
    let path = format!("/api/sessions/{}", key.id);
    let mut attempt = 0;
    let status = loop {
        if !*loops.mounted.borrow() {
            return;
        }
        let status = match portal.delete(&path).send().await {
            Ok(response) => match outcome(response.status()) {
                Outcome::Done => None,
                Outcome::Pending => Some(CloseStatus::Closing),
                Outcome::Failed => Some(CloseStatus::Failed(utils::error_body(response).await)),
            },
            Err(error) => Some(CloseStatus::Failed(format!("network error: {error}"))),
        };
        match status {
            Some(CloseStatus::Closing) if attempt < MAX_ATTEMPTS => {
                set(CloseStatus::Closing);
                TimeoutFuture::new(retry_delay(attempt)).await;
                attempt += 1;
            }
            Some(CloseStatus::Closing) => break Some(CloseStatus::Slow),
            other => break other,
        }
    };
    loops.in_flight.borrow_mut().remove(&key);
    if !*loops.mounted.borrow() {
        return;
    }
    match status {
        None => {
            dispatch.dispatch(CloseAction::Clear(key));
            refresh.emit(());
        }
        Some(status) => set(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_outcomes() {
        assert_eq!(outcome(204), Outcome::Done);
        assert_eq!(outcome(404), Outcome::Done);
        assert_eq!(outcome(202), Outcome::Pending);
        assert_eq!(outcome(409), Outcome::Failed);
        assert_eq!(outcome(503), Outcome::Failed);
    }

    #[test]
    fn retries_back_off_then_hold() {
        assert_eq!(retry_delay(0), 1_000);
        assert_eq!(retry_delay(3), 8_000);
        assert_eq!(retry_delay(40), 8_000);
    }
}
