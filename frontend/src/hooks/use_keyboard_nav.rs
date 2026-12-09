//! Hook for two-mode keyboard navigation (edit mode / nav mode).

use crate::pages::dashboard::{load_nav_mode_shortcut, PortalSession};
use crate::portal_client::SessionKey;
use gloo::events::{EventListener, EventListenerOptions, EventListenerPhase};
use std::collections::HashSet;
use wasm_bindgen::JsCast;
use web_sys::KeyboardEvent;
use yew::prelude::*;

/// Singleton, app-modal overlays that own the keyboard while they are open.
///
/// Each of these mounts only while it is actually open and there is at most one
/// on screen, so a document-wide "does it exist" test is a faithful proxy for
/// "is it open". Per-pane dialogs must **not** be listed here — see
/// [`answering_permission_dialog`] for why.
const MODAL_OVERLAY_SELECTOR: &str = ".sched-overlay, .share-dialog-overlay, .help-overlay, \
     .launch-dialog-backdrop, .modal-overlay, .full-page-modal, .health-timer-overlay, .ready-backdrop";

/// True while one of the [`MODAL_OVERLAY_SELECTOR`] overlays is open, so its own
/// keys (Esc / backdrop click) win and nav shortcuts don't fire underneath it.
pub(crate) fn modal_overlay_open() -> bool {
    gloo::utils::document()
        .query_selector(MODAL_OVERLAY_SELECTOR)
        .ok()
        .flatten()
        .is_some()
}

/// True while keyboard focus sits inside a permission dialog — the permission
/// prompt, the AskUserQuestion answer card, or the exit-plan-mode prompt (all
/// three dialog roots are `<div class="permission-prompt …">`).
///
/// The dialog's own handler binds `j`/`k`/arrows/`Enter` and calls only
/// `prevent_default()`, not `stop_propagation()`, so those keys bubble on into
/// the nav handler. Without this test a single press would drive navigation *and*
/// leak into the choice UI (#1413).
///
/// Scoping to **focus** rather than existence is load-bearing. Every activated
/// session keeps its `SessionView` — and therefore its permission dialog —
/// mounted; non-focused panes are merely `display: none`. A document-wide
/// existence test consequently matched dialogs belonging to *invisible
/// background* sessions, so one background session waiting on a permission
/// prompt disabled Cmd+K and every nav key across the whole dashboard, right
/// when many live sessions make navigation most useful. Asking whether the user
/// is actually *answering* a dialog keeps the #1413 protection while confining
/// it to the dialog in hand.
///
/// The `div.` qualifier stays deliberate: transcript tool renderers also emit
/// `<span class="permission-prompt">` for each requested-permission line
/// (`tool_renderers/interactive.rs`), and a bare `.permission-prompt` would
/// match that historical transcript content (#1558).
fn answering_permission_dialog() -> bool {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let Some(active) = doc.active_element() else {
        return false;
    };
    active
        .closest("div.permission-prompt")
        .ok()
        .flatten()
        .is_some()
}

/// Focus the message input of the currently-focused session view, so leaving
/// Nav mode via `i`/`Enter` returns the caret to the composer. When vim mode is
/// on, the box was reset to INSERT as it handed off to Nav, so this lands the
/// user ready to type.
fn focus_active_message_input() {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    // A leadless working group has no composer; background panes stay mounted.
    let el = doc
        .query_selector(".session-view.focused .message-input")
        .ok()
        .flatten();
    if let Some(input) = el
        .as_ref()
        .and_then(|e| e.dyn_ref::<web_sys::HtmlElement>())
    {
        let _ = input.focus();
    }
}

/// If keyboard focus has escaped the dashboard's `.focus-flow-container` (for
/// example onto `<body>` after a full-page Settings/Admin modal closed without
/// restoring focus), pull it onto the container, which carries `tabindex=0`.
///
/// The nav-mode movement keys (`j`/`k`/`h`/`l`, numbers, `Enter`) are handled by
/// that container's *bubble-phase* `onkeydown`, so they only fire while focus
/// sits inside it. The Ctrl/Cmd+K toggle now works from anywhere (a document
/// capture-phase listener), so it can flip into Nav mode while focus is outside
/// the container — this re-homes focus so the movement keys land afterwards.
/// When focus is already within the container (the common case: the composer is
/// focused) this is a no-op, preserving the existing "composer keeps DOM focus
/// in nav mode" behavior.
///
/// A permission dialog counts as "focus has escaped" even though it sits inside
/// the container: [`answering_permission_dialog`] stands the movement keys down
/// while it holds focus, so entering Nav mode without moving focus off it would
/// leave Nav mode reachable but inert. Pulling focus to the container hands the
/// movement keys back, and the dialog stays on screen to answer with the mouse
/// or after toggling back.
fn ensure_focus_in_dashboard() {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let Some(container) = doc.query_selector(".focus-flow-container").ok().flatten() else {
        return;
    };
    let inside = doc
        .active_element()
        .map(|a| container.contains(Some(a.unchecked_ref::<web_sys::Node>())))
        .unwrap_or(false);
    if !inside || answering_permission_dialog() {
        if let Some(el) = container.dyn_ref::<web_sys::HtmlElement>() {
            let _ = el.focus();
        }
    }
}

/// Look up the focused session's transcript ("text window") element. Shared by the
/// nav-mode transcript-scroll helpers (`j`/`k` and `gg`).
fn focused_transcript() -> Option<web_sys::Element> {
    let doc = web_sys::window().and_then(|w| w.document())?;
    doc.query_selector(".session-view.focused .session-view-messages")
        .ok()
        .flatten()
}

/// Scroll the focused session's transcript ("text window") by a few lines.
/// Nav-mode `j`/`k` drive this. Only `scrollTop` is moved here: the transcript's
/// own scroll listener reconciles live tailing afterwards, so scrolling up pauses
/// the tail and reveals the "Jump to live" pill, and scrolling back to the bottom
/// resumes it — the same DOM-only approach vim NORMAL uses for the transcript.
fn scroll_focused_transcript(down: bool) {
    let Some(messages) = focused_transcript() else {
        return;
    };
    // A few lines per press: brisk enough to read through output without the
    // overshoot of the half-page (Ctrl-d) jumps, and always past the ~50px
    // at-bottom threshold so a single `k` reliably leaves live tailing.
    let step = (messages.client_height() / 8).max(60);
    let delta = if down { step } else { -step };
    messages.set_scroll_top(messages.scroll_top() + delta);
}

/// Jump the focused session's transcript to the very top. Nav-mode `gg` drives
/// this. Like `k`, moving `scrollTop` off the bottom pauses live tailing and
/// reveals the "Jump to live" pill (reconciled by the transcript's own scroll
/// listener) — the counterpart to `G`, which jumps to the latest message.
fn scroll_focused_transcript_to_top() {
    if let Some(messages) = focused_transcript() {
        messages.set_scroll_top(0);
    }
}

/// Attach a window-level, capture-phase `keydown` listener that fires
/// `on_interrupt` on `Ctrl+Z`, in **every** mode — edit, nav, and vim
/// NORMAL/INSERT.
///
/// Capture phase is essential: it runs before the composer's and vim's own key
/// handlers, so no mode can shadow the interrupt. Bound to Ctrl specifically
/// (not Cmd), leaving the platform undo shortcut (`Cmd+Z` on macOS) untouched.
#[hook]
pub fn use_interrupt_hotkey(on_interrupt: Callback<()>) {
    // Hold the latest callback in a ref, refreshed every render, so the
    // once-registered listener always invokes the *current* one. Without this,
    // `use_effect_with((), …)` runs a single time and captures the first
    // render's `on_interrupt` forever — and that callback's `interrupt_signal`
    // handle is pinned to its initial value (0). Every Ctrl+Z would then set the
    // signal to the same number (1), so only the first press registers as a
    // change and every later interrupt is silently dropped.
    let latest = use_mut_ref(|| on_interrupt.clone());
    *latest.borrow_mut() = on_interrupt;

    use_effect_with((), move |_| {
        let options = EventListenerOptions {
            phase: EventListenerPhase::Capture,
            passive: false,
        };
        let listener = EventListener::new_with_options(
            &gloo::utils::document(),
            "keydown",
            options,
            move |event| {
                let Some(ke) = event.dyn_ref::<KeyboardEvent>() else {
                    return;
                };
                if ke.ctrl_key() && !ke.meta_key() && ke.key().eq_ignore_ascii_case("z") {
                    ke.prevent_default();
                    ke.stop_propagation();
                    latest.borrow().emit(());
                }
            },
        );
        move || drop(listener)
    });
}

/// A group can represent multiple session indices, or none at all. Follow the
/// rendered rail for group navigation so its numbering, host order and hidden
/// section match exactly what the user can select with the mouse.
fn navigate_grouped_rail(key: &str, shift_tab: bool, nav_mode: bool) -> bool {
    if !shift_tab && !nav_mode {
        return false;
    }
    let number = key.parse::<usize>().ok().filter(|n| (1..=9).contains(n));
    let forward = shift_tab || matches!(key, "ArrowDown" | "ArrowRight" | "l" | "w");
    if !forward && number.is_none() && !matches!(key, "ArrowUp" | "ArrowLeft" | "h") {
        return false;
    }
    let Some(rail) = gloo::utils::document()
        .query_selector(".session-rail[data-grouped='true']")
        .ok()
        .flatten()
    else {
        return false;
    };
    let selector = if number.is_some() {
        ".session-pill"
    } else {
        ".session-pill:not(.hidden)"
    };
    let Ok(nodes) = rail.query_selector_all(selector) else {
        return true;
    };
    let pills: Vec<_> = (0..nodes.length())
        .filter_map(|i| nodes.item(i)?.dyn_into::<web_sys::HtmlElement>().ok())
        .collect();
    if pills.is_empty() {
        return true;
    }
    let current = pills
        .iter()
        .position(|pill| pill.matches(".focused").unwrap_or(false));
    let index = if let Some(number) = number {
        number - 1
    } else if forward {
        current.map_or(0, |i| (i + 1) % pills.len())
    } else {
        (current.unwrap_or(0) + pills.len() - 1) % pills.len()
    };
    if let Some(pill) = pills.get(index) {
        pill.click();
    }
    true
}

/// Configuration for the keyboard navigation hook.
pub struct KeyboardNavConfig {
    /// All sessions (sorted in display order)
    pub sessions: Vec<PortalSession>,
    /// Currently focused session index
    pub focused_index: usize,
    /// Set of hidden sessions
    pub hidden_sessions: HashSet<SessionKey>,
    /// Callback when session selection changes
    pub on_select: Callback<usize>,
    /// Callback to activate a session (mark it as having been viewed)
    pub on_activate: Callback<SessionKey>,
    /// Callback to open the keyboard-shortcuts help overlay (`?`)
    pub on_show_help: Callback<()>,
    /// Callback to open a new session (nav-mode `n`)
    pub on_new_session: Callback<()>,
    /// Callback to delete a session, given its key (nav-mode `d` on the focused session)
    pub on_delete: Callback<SessionKey>,
    /// Callback to jump the focused session's transcript to the newest message
    /// and resume live tailing (nav-mode `G`).
    pub on_jump_to_latest: Callback<()>,
    /// Callback to interrupt the focused session's running agent (nav-mode
    /// `x`). Same action as `Ctrl+Z`, exposed as a single nav-mode key (#1330).
    pub on_interrupt: Callback<()>,
    /// Callback to collapse (hide) / expand (show) a session, given its key
    /// (nav-mode `c` on the focused session). Reuses the rail's Hide toggle, so
    /// a collapsed session drops into the rail's hidden group and out of
    /// focus/keyboard rotation.
    pub on_toggle_hidden: Callback<SessionKey>,
}

/// Return value from the use_keyboard_nav hook.
pub struct UseKeyboardNav {
    /// Whether currently in navigation mode
    pub nav_mode: bool,
    /// Callback to handle keydown events
    pub on_keydown: Callback<KeyboardEvent>,
}

/// Hook for managing two-mode keyboard navigation.
///
/// `Ctrl`/`Cmd`+`K` is the single mode toggle: it flips between edit mode and
/// Nav mode from anywhere. It is deliberately the *only* way to switch modes —
/// Escape no longer enters Nav mode (it kept ejecting people from the composer
/// mid-type). Session management then uses single-letter nav-mode keys, which
/// never collide with browser shortcuts.
///
/// The mode toggle is Ctrl/Cmd+K by default and configurable in Settings >
/// Appearance ([`crate::pages::dashboard::NavModeShortcut`]); "Ctrl/Cmd+K"
/// below means whichever chord is configured.
///
/// Edit Mode (default):
/// - Typing works normally
/// - Ctrl/Cmd+K -> Nav Mode
/// - Shift+Tab -> next active session (skips hidden)
///
/// Nav Mode:
/// - Arrow keys / `h` / `l` move between sessions
/// - `j` / `k` scroll the focused session's transcript down / up
/// - `gg` jumps to the top of the focused transcript (`G` jumps to the latest)
/// - Numbers 1-9 select directly (stays in Nav mode)
/// - n -> new session (launch dialog), then Edit Mode
/// - d -> delete the focused session (via the confirm modal), then Edit Mode
/// - x -> interrupt the focused session's agent, then Edit Mode
/// - c -> collapse (hide) / expand (show) the focused session, then Edit Mode
/// - w -> next waiting session
/// - Enter -> accept the current pane and return to Edit Mode
/// - Ctrl/Cmd+K -> back to Edit Mode
///
/// `?` opens the keyboard-shortcuts help overlay whenever focus is not in the
/// message textarea (i.e. in nav mode, or in edit mode with a non-text element
/// focused).
///
/// Interrupt (`Ctrl+Z`) is handled separately by [`use_interrupt_hotkey`], which
/// uses a window capture-phase listener so it fires in every mode.
#[hook]
pub fn use_keyboard_nav(config: KeyboardNavConfig) -> UseKeyboardNav {
    let nav_mode = use_state(|| false);
    // Live handle to `nav_mode` for the document-level toggle listener below.
    // That listener is registered once (`use_effect_with((), …)`), so a handle
    // captured directly would be pinned to the first render's value; refreshing
    // this ref every render lets the listener read and set the *current* state
    // (same trick `use_interrupt_hotkey` uses for its callback).
    let nav_mode_handle = use_mut_ref(|| nav_mode.clone());
    *nav_mode_handle.borrow_mut() = nav_mode.clone();
    // "Pending g" state for the two-press `gg` (jump to top). A first `g` arms it
    // by parking a short disarm timeout here; a second `g` (while armed) fires and
    // any other nav-mode key clears it. Held in a ref so arming doesn't re-render.
    // The `Timeout`'s presence is the armed flag; dropping it cancels the disarm.
    let pending_g = use_mut_ref(|| None::<gloo::timers::callback::Timeout>);

    let on_keydown = {
        let nav_mode = nav_mode.clone();
        let pending_g = pending_g.clone();
        let sessions = config.sessions.clone();
        let focused_index = config.focused_index;
        let hidden_sessions = config.hidden_sessions.clone();
        let on_select = config.on_select.clone();
        let on_activate = config.on_activate.clone();
        let on_show_help = config.on_show_help.clone();
        let on_new_session = config.on_new_session.clone();
        let on_delete = config.on_delete.clone();
        let on_jump_to_latest = config.on_jump_to_latest.clone();
        let on_interrupt = config.on_interrupt.clone();
        let on_toggle_hidden = config.on_toggle_hidden.clone();
        Callback::from(move |e: KeyboardEvent| {
            // Stand the movement keys down while something else owns the
            // keyboard: an app-modal overlay, or a permission dialog the user is
            // currently answering.
            if modal_overlay_open() || answering_permission_dialog() {
                return;
            }
            let in_nav_mode = *nav_mode;
            if navigate_grouped_rail(&e.key(), e.shift_key() && e.key() == "Tab", in_nav_mode) {
                e.prevent_default();
                return;
            }
            let len = sessions.len();

            // Helper: navigate to next non-hidden session
            let navigate_to_next_active = |current: usize| -> Option<usize> {
                if len == 0 {
                    return None;
                }
                for i in 1..=len {
                    let idx = (current + i) % len;
                    if let Some(session) = sessions.get(idx) {
                        if !hidden_sessions.contains(&session.key) {
                            return Some(idx);
                        }
                    }
                }
                None
            };

            // Helper: navigate by delta, skipping hidden sessions
            let navigate_by_delta = |current: usize, delta: i32| -> Option<usize> {
                if len == 0 {
                    return None;
                }

                let non_hidden_count = sessions
                    .iter()
                    .filter(|s| !hidden_sessions.contains(&s.key))
                    .count();

                // If all sessions are hidden, allow normal navigation
                if non_hidden_count == 0 {
                    return Some((current as i32 + delta).rem_euclid(len as i32) as usize);
                }

                // Skip hidden sessions when navigating
                let step = if delta > 0 { 1 } else { len - 1 };
                let mut new_index = current;

                for _ in 0..len {
                    new_index = (new_index + step) % len;
                    if let Some(session) = sessions.get(new_index) {
                        if !hidden_sessions.contains(&session.key) {
                            return Some(new_index);
                        }
                    }
                }
                None
            };

            // Shift+Tab always jumps to next active session (works in both modes)
            if e.shift_key() && e.key() == "Tab" {
                e.prevent_default();
                if let Some(new_idx) = navigate_to_next_active(focused_index) {
                    if let Some(session) = sessions.get(new_idx) {
                        on_activate.emit(session.key);
                    }
                    on_select.emit(new_idx);
                }
                return;
            }

            // Ctrl/Cmd+K (the single mode toggle) is deliberately NOT handled
            // here. It lives in a document capture-phase listener registered at
            // the end of this hook, so it fires from anywhere — including when
            // focus has left `.focus-flow-container` (this element-scoped
            // bubble-phase handler only sees keys while focus is inside the
            // container, so a Cmd+K on `<body>` after a full-page modal closed
            // never reached it). See the toggle listener below.

            // `?` opens the keyboard-shortcuts help overlay, unless the user is
            // typing into a text field (textarea/input). In nav mode the
            // textarea keeps DOM focus, so allow it explicitly there.
            if e.key() == "?" {
                let target_is_text_input = e
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .map(|el| {
                        let tag = el.tag_name();
                        tag.eq_ignore_ascii_case("textarea") || tag.eq_ignore_ascii_case("input")
                    })
                    .unwrap_or(false);
                if in_nav_mode || !target_is_text_input {
                    e.prevent_default();
                    on_show_help.emit(());
                    return;
                }
            }

            // An action key (`n`, `d`, `x`, `c`) is a one-shot command: once it
            // runs, Nav mode ends. `n` and `d` open a dialog that takes focus,
            // so only the mode drops; `x` and `c` hand focus back to the
            // composer. Movement and scrolling keys stay in Nav mode.
            let finish_command = |focus_composer: bool| {
                nav_mode.set(false);
                if focus_composer {
                    // Deferred so `c`'s switch to the next session has rendered
                    // its `.focused` pane before the composer is looked up.
                    gloo::timers::callback::Timeout::new(0, focus_active_message_input).forget();
                }
            };

            if in_nav_mode {
                // Navigation Mode. Ctrl/Cmd+K (handled above) toggles back to
                // edit mode from anywhere; Enter (below) also returns to edit
                // mode once you've landed on a pane, and an action key returns
                // once it has run.
                //
                // Disarm any pending `gg` first: a second `g` fires only if the
                // press right before it was also `g`, so every other key clears
                // the arm. Capture whether it *was* armed for the `g` arm below.
                let g_was_armed = pending_g.borrow().is_some();
                *pending_g.borrow_mut() = None;
                match e.key().as_str() {
                    "ArrowUp" | "ArrowLeft" | "h" => {
                        e.prevent_default();
                        if let Some(new_idx) = navigate_by_delta(focused_index, -1) {
                            if let Some(session) = sessions.get(new_idx) {
                                on_activate.emit(session.key);
                            }
                            on_select.emit(new_idx);
                        }
                    }
                    "ArrowDown" | "ArrowRight" | "l" => {
                        e.prevent_default();
                        if let Some(new_idx) = navigate_by_delta(focused_index, 1) {
                            if let Some(session) = sessions.get(new_idx) {
                                on_activate.emit(session.key);
                            }
                            on_select.emit(new_idx);
                        }
                    }
                    "j" => {
                        // Scroll the focused transcript down. Session switching
                        // moved to the arrows / `h` / `l` so the vim-familiar
                        // `j`/`k` can scroll the text window instead.
                        e.prevent_default();
                        scroll_focused_transcript(true);
                    }
                    "k" => {
                        // Scroll the focused transcript up.
                        e.prevent_default();
                        scroll_focused_transcript(false);
                    }
                    "g" => {
                        // `gg` (vim): a first `g` arms; a second fires a jump to
                        // the very top of the focused transcript. Like `k`, that
                        // pauses live tailing and shows the "Jump to live" pill —
                        // the counterpart to `G` (jump to latest). Stays in nav
                        // mode. A lone `g` was previously unbound (fell through the
                        // digit handler harmlessly), so nothing else regresses.
                        e.prevent_default();
                        if g_was_armed {
                            scroll_focused_transcript_to_top();
                        } else {
                            let disarm = pending_g.clone();
                            *pending_g.borrow_mut() =
                                Some(gloo::timers::callback::Timeout::new(600, move || {
                                    *disarm.borrow_mut() = None;
                                }));
                        }
                    }
                    "w" => {
                        e.prevent_default();
                        if let Some(new_idx) = navigate_to_next_active(focused_index) {
                            if let Some(session) = sessions.get(new_idx) {
                                on_activate.emit(session.key);
                            }
                            on_select.emit(new_idx);
                        }
                    }
                    "n" => {
                        // Open a new session (launch dialog).
                        e.prevent_default();
                        on_new_session.emit(());
                        finish_command(false);
                    }
                    "d" => {
                        // Delete the focused session. Routes through the confirm
                        // modal (RequestDelete), so this is not instantly
                        // destructive.
                        e.prevent_default();
                        if let Some(session) = sessions.get(focused_index) {
                            on_delete.emit(session.key);
                        }
                        finish_command(false);
                    }
                    "x" => {
                        // Interrupt the focused session's running agent — the
                        // same action as Ctrl+Z, as a single nav-mode key
                        // (#1330). Non-destructive (the transcript/session stay);
                        // `d` remains the destructive close-with-confirm.
                        e.prevent_default();
                        on_interrupt.emit(());
                        finish_command(true);
                    }
                    "c" => {
                        // Collapse (hide) / expand (show) the focused session,
                        // reusing the rail's Hide toggle — a keyboard path to
                        // tuck a session out of rotation without the kebab menu.
                        // When collapsing the focused session, advance focus to
                        // the next active session so you land on something you're
                        // working with rather than the pane you just hid.
                        e.prevent_default();
                        if let Some(session) = sessions.get(focused_index) {
                            let was_hidden = hidden_sessions.contains(&session.key);
                            on_toggle_hidden.emit(session.key);
                            if !was_hidden {
                                if let Some(new_idx) = navigate_to_next_active(focused_index) {
                                    if new_idx != focused_index {
                                        if let Some(next) = sessions.get(new_idx) {
                                            on_activate.emit(next.key);
                                        }
                                        on_select.emit(new_idx);
                                    }
                                }
                            }
                        }
                        finish_command(true);
                    }
                    "G" => {
                        // Jump the focused session's transcript to the newest
                        // message and resume live tailing. Stays in nav mode
                        // (like the other nav keys), matching vim's "go to end".
                        e.prevent_default();
                        on_jump_to_latest.emit(());
                    }
                    "Enter" => {
                        // Enter accepts the current pane and drops back to edit
                        // mode, refocusing the composer — a lighter-weight exit
                        // than Ctrl/Cmd+K once you've navigated to the pane you
                        // want. (The composer is inert in nav mode, so this Enter
                        // never submits a message.)
                        e.prevent_default();
                        nav_mode.set(false);
                        focus_active_message_input();
                    }
                    key => {
                        // Number keys 1-9 select the Nth session *as shown in the
                        // rail*. The rail (session_rail.rs) numbers the visible
                        // sessions in `sessions` (already display-sorted) order,
                        // hiding manually-hidden and cron/scheduled sessions — so
                        // we must use the exact same order and filter here, or the
                        // number won't match the badge the user sees.
                        if let Ok(num) = key.parse::<usize>() {
                            if (1..=9).contains(&num) {
                                let visible_indices: Vec<usize> = sessions
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, s)| {
                                        !hidden_sessions.contains(&s.key)
                                            && s.info.scheduled_task_id.is_none()
                                    })
                                    .map(|(idx, _)| idx)
                                    .collect();
                                if let Some(&actual_idx) = visible_indices.get(num - 1) {
                                    e.prevent_default();
                                    if let Some(session) = sessions.get(actual_idx) {
                                        on_activate.emit(session.key);
                                    }
                                    on_select.emit(actual_idx);
                                    // Stay in Nav mode after jumping so rapid
                                    // switching doesn't need a re-toggle; use
                                    // Ctrl/Cmd+K to return to the composer.
                                }
                            }
                        }
                    }
                }
            }
            // Edit mode has no mode key: Ctrl/Cmd+K (the document listener below)
            // is the only way into Nav mode. Escape intentionally does nothing
            // here anymore.
        })
    };

    // Ctrl/Cmd+K toggles Nav mode from *anywhere*, via a document capture-phase
    // listener — mirroring `use_interrupt_hotkey`. It used to live only in the
    // `.focus-flow-container` bubble-phase `onkeydown`, which meant the toggle
    // silently died whenever focus escaped that container (e.g. closing a
    // full-page Settings/Admin modal drops focus to `<body>`, which is outside
    // the container, so the keydown never bubbled to the handler). Capturing at
    // the document catches Cmd+K wherever focus currently sits.
    {
        let nav_mode_handle = nav_mode_handle.clone();
        use_effect_with((), move |_| {
            let options = EventListenerOptions {
                phase: EventListenerPhase::Capture,
                passive: false,
            };
            let listener = EventListener::new_with_options(
                &gloo::utils::document(),
                "keydown",
                options,
                move |event| {
                    let Some(ke) = event.dyn_ref::<KeyboardEvent>() else {
                        return;
                    };
                    if !(ke.ctrl_key() || ke.meta_key() || ke.alt_key()) {
                        return;
                    }
                    // Read the preference per chord so a change in Settings
                    // applies without a reload.
                    if !load_nav_mode_shortcut().matches(
                        ke.ctrl_key(),
                        ke.meta_key(),
                        ke.alt_key(),
                        &ke.key(),
                        &ke.code(),
                    ) {
                        return;
                    }
                    // Stand down while an app-modal overlay owns the keyboard, so
                    // its Esc / backdrop keys win and Nav mode doesn't flip
                    // underneath a full-screen dialog.
                    //
                    // Deliberately *not* gated on permission dialogs, unlike the
                    // movement keys above. Ctrl/Cmd+K is an unambiguous chord that
                    // nothing else binds, and it is the only way into Nav mode, so
                    // gating it on other UI state is what made the toggle feel
                    // randomly dead. Entering Nav mode moves focus off the dialog
                    // (see `ensure_focus_in_dashboard`), which is what releases the
                    // movement keys.
                    if modal_overlay_open() {
                        return;
                    }
                    // Own the chord outright: stop the browser's default Cmd+K and
                    // keep it from reaching the composer/container handlers.
                    ke.prevent_default();
                    ke.stop_propagation();
                    let nav_mode = nav_mode_handle.borrow();
                    if **nav_mode {
                        // Leaving Nav mode: return the caret to the composer.
                        nav_mode.set(false);
                        focus_active_message_input();
                    } else {
                        // Entering Nav mode: re-home focus into the dashboard
                        // container if it had escaped, so the movement keys land.
                        nav_mode.set(true);
                        ensure_focus_in_dashboard();
                    }
                },
            );
            move || drop(listener)
        });
    }

    UseKeyboardNav {
        nav_mode: *nav_mode,
        on_keydown,
    }
}

#[cfg(test)]
mod tests {
    use super::MODAL_OVERLAY_SELECTOR;

    /// Every activated session keeps its pane — and any permission dialog in it —
    /// mounted while merely `display: none`. Matching permission dialogs by
    /// existence therefore tripped on invisible background sessions and killed
    /// Cmd+K dashboard-wide. Permission dialogs are gated on *focus* instead, so
    /// they must never be reintroduced into this existence-tested selector.
    #[test]
    fn modal_overlay_selector_excludes_per_pane_permission_dialogs() {
        assert!(
            !MODAL_OVERLAY_SELECTOR.contains("permission-prompt"),
            "permission dialogs are per-pane and stay mounted in hidden panes; \
             gate them on focus via answering_permission_dialog() instead"
        );
    }

    /// The singleton overlays that genuinely own the keyboard must all stay
    /// covered, so nav keys don't fire underneath them.
    #[test]
    fn modal_overlay_selector_covers_every_app_modal() {
        for class in [
            ".sched-overlay",
            ".share-dialog-overlay",
            ".help-overlay",
            ".launch-dialog-backdrop",
            ".modal-overlay",
            ".full-page-modal",
            ".ready-backdrop",
            ".health-timer-overlay",
        ] {
            assert!(
                MODAL_OVERLAY_SELECTOR.contains(class),
                "{class} missing from the modal-overlay guard"
            );
        }
    }
}
