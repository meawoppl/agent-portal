//! Browser lifecycle events can arrive together after a freeze or BFCache
//! restore. Consume the hidden interval once. A wall-clock gap also catches
//! laptops sleeping with the dashboard still in the foreground.
use gloo::{events::EventListener, timers::callback::Interval};
use std::{cell::RefCell, rc::Rc};

const RECONNECT_MS: f64 = 30_000.;
const RELOAD_HISTORY_MS: f64 = 300_000.;

pub(super) fn listen(
    mut recover: impl FnMut(bool) + 'static,
) -> Option<(Vec<EventListener>, Interval)> {
    let win = web_sys::window()?;
    let doc = win.document()?;
    let now = js_sys::Date::now();
    let mut last = now;
    let mut hidden_since = doc.hidden().then_some(now);
    let observe = Rc::new(RefCell::new(move |hidden: bool| {
        let now = js_sys::Date::now();
        if hidden {
            hidden_since.get_or_insert(now);
        } else {
            let gap = now - hidden_since.take().unwrap_or(last);
            if gap >= RECONNECT_MS {
                recover(gap >= RELOAD_HISTORY_MS);
            }
        }
        last = now;
    }));
    let check = {
        let doc = doc.clone();
        let observe = observe.clone();
        move || observe.borrow_mut()(doc.hidden())
    };
    let listeners = vec![
        EventListener::new(&doc, "visibilitychange", {
            let check = check.clone();
            move |_| check()
        }),
        EventListener::new(&win, "pageshow", {
            let check = check.clone();
            move |_| check()
        }),
        EventListener::new(&win, "focus", {
            let check = check.clone();
            move |_| check()
        }),
        EventListener::new(&win, "pagehide", move |_| observe.borrow_mut()(true)),
    ];
    Some((listeners, Interval::new(10_000, check)))
}
