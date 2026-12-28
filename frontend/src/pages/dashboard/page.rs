//! Dashboard page - Main session management interface

use super::page_bootstrap::use_dashboard_bootstrap;
use super::page_focus::use_dashboard_focus;
use super::page_state::{
    active_session_ids, DashboardSessionAction, DashboardSessionState, DashboardUiAction,
    DashboardUiState,
};
use super::session_order;
use super::session_rail::{ActivityRef, AgentMessageBroadcast, BroadcastRef, SessionRail};
use super::session_view::SessionView;
use super::types::{
    load_group_by_host, load_header_collapsed, load_hidden_sessions, load_inactive_hidden,
    load_nav_mode_shortcut, load_pill_width, load_rail_position, load_reading_width,
    load_side_rail_width, load_working_groups_enabled, reading_width_css, save_header_collapsed,
    save_hidden_sessions, save_inactive_hidden, PortalSession,
};
use super::working_groups::{
    use_working_groups, GroupDialog, GroupEditor, GroupManager, WorkerCards,
};
use crate::components::{
    ConfirmModal, ConfirmModalStyle, HelpOverlay, LaunchDialog, OnboardingTutorial, ServiceMonitor,
};
use crate::hooks::{
    use_client_websocket, use_interrupt_hotkey, use_keyboard_nav, use_sessions, KeyboardNavConfig,
};
use crate::pages::admin::AdminPage;
use crate::pages::history::{HistoryBrowserPage, HistoryTranscriptPage};
use crate::portal_client::{use_portal, PortalClient, SessionKey};
use crate::utils;
use crate::{DashboardDepth, Route, SettingsRoute};
use gloo::events::EventListener;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::MouseEvent;
use yew::prelude::*;
use yew_router::prelude::*;

// =============================================================================
// Dashboard Page - Main Orchestrating Component
// =============================================================================

/// Notification launches route to `/dashboard?session=<uuid>` both on cold
/// loads and inside an existing app. Strip the query after selecting the
/// session so refresh / back navigation cannot re-fire a stale selection.
#[derive(Clone, PartialEq, Eq, Deserialize)]
struct DeepLinkQuery {
    #[serde(default)]
    session: Option<String>,
}

fn mobile_dashboard_query() -> Option<web_sys::MediaQueryList> {
    // Keep this query aligned with session-mobile.css. On mobile browsers,
    // innerWidth can include overflowing content even when CSS still matches
    // the phone viewport, which would incorrectly mount the desktop rail and
    // hydrate background sessions.
    web_sys::window().and_then(|window| window.match_media("(max-width: 768px)").ok().flatten())
}

/// Mirror the dashboard's CSS breakpoint in component state because mobile
/// session selection controls whether a SessionView (and therefore its REST
/// hydration and websocket subscription) exists at all.
#[hook]
fn use_mobile_dashboard() -> bool {
    let is_mobile = use_state_eq(|| mobile_dashboard_query().is_some_and(|query| query.matches()));
    {
        let is_mobile = is_mobile.clone();
        use_effect_with((), move |_| {
            let listener = mobile_dashboard_query().map(|query| {
                // Reconcile any viewport change between first render and
                // effect installation, then follow the CSS breakpoint itself.
                is_mobile.set(query.matches());
                EventListener::new(&query.clone(), "change", move |_| {
                    is_mobile.set(query.matches());
                })
            });
            move || drop(listener)
        });
    }
    *is_mobile
}

/// The session behind `key`, for page-level actions that must reach the
/// portal it lives on.
fn find_session(sessions: &[PortalSession], key: SessionKey) -> Option<&PortalSession> {
    sessions.iter().find(|s| s.key == key)
}

/// The home portal plus each other portal the dashboard holds sessions on,
/// once each.
fn distinct_portals(home: PortalClient, sessions: &[PortalSession]) -> Vec<PortalClient> {
    let mut portals = vec![home];
    for session in sessions {
        if !portals.iter().any(|p| p.conn() == session.portal.conn()) {
            portals.push(session.portal.clone());
        }
    }
    portals
}

#[function_component(DashboardPage)]
pub fn dashboard_page() -> Html {
    let is_mobile_dashboard = use_mobile_dashboard();
    // Use the sessions hook for fetching and polling
    let sessions_hook = use_sessions();
    let sessions = sessions_hook.sessions.clone();
    let loading = sessions_hook.loading;

    let ws_hook = use_client_websocket();
    let federation = use_context::<crate::federation::Federation>();
    let home_portal = use_portal();
    let home_user = home_portal.account_id();
    let server_shutdown_reason = ws_hook.shutdown_reason.clone();
    let update_available = ws_hook.update_available.clone();
    let bootstrap = use_dashboard_bootstrap();
    let is_admin = bootstrap.is_admin;
    let current_user_id = bootstrap.current_user_id;
    let app_title = bootstrap.app_title;
    let server_version = bootstrap.server_version;
    let git_hash = bootstrap.git_hash;
    let build_time = bootstrap.build_time;
    let archive_enabled = bootstrap.archive_enabled;
    let stt_enabled = bootstrap.stt_enabled;
    // DOM order of the session-view wrappers from the previous render; see
    // `session_order::stable_view_order`.
    let view_dom_order = use_mut_ref(Vec::<SessionKey>::new);
    let waiting_outline = use_state(super::load_waiting_outline);
    let working_pulse = use_state(super::load_working_pulse);
    let pill_width = use_state(load_pill_width);
    let side_rail_width = use_state(load_side_rail_width);
    let reading_width = use_state(load_reading_width);
    let working_groups_enabled = use_state(load_working_groups_enabled);

    // Push-driven session refresh: the backend broadcasts
    // `ServerToClient::LaunchSessionResult` the moment the launcher's
    // proxy registers (or fails). The WS hook ticks
    // `launch_event_counter` on each such frame; we hang a
    // `use_effect_with` on it so the freshly-launched session shows up in
    // the rail at the exact moment it becomes findable, instead of
    // waiting up to the 5 s steady-poll tick. Initial value 0 is skipped
    // so the mount doesn't fire a redundant refresh on top of the hook's
    // own initial fetch.
    {
        let refresh = sessions_hook.refresh.clone();
        use_effect_with(ws_hook.launch_event_counter, move |&c| {
            if c > 0 {
                refresh.emit(());
            }
            || ()
        });
    }

    // UI state
    let ui_state = use_reducer_eq(|| {
        DashboardUiState::new(
            load_inactive_hidden(),
            load_rail_position(),
            load_group_by_host(),
            load_header_collapsed(),
        )
    });
    // Focus is tracked by `session_id` (the source of truth), not by array
    // index — see `session_order` / issue #1094. The display index is derived
    // from this each render, so a reordered poll never bounces focus onto a
    // different session.
    let session_state =
        use_reducer_eq(|| DashboardSessionState::new(load_hidden_sessions(home_user)));
    // Activity buffer: mutations don't trigger page re-renders.
    // SessionRail reads this on its own 100 ms tick instead.
    let activity_timestamps = use_memo((), |_| ActivityRef::default());
    let agent_message_broadcasts = use_memo((), |_| BroadcastRef::default());

    // Get DB-authoritative sessions in a total, deterministic display order
    // (see `session_order`). A disconnected, unpaused session is
    // desired-running and should stay visible while the launcher reconciles it.
    // Live model overlay for the pill's model watermark. The persisted
    // `last_model` remains the durable fallback when this trend window rolls.
    // The metrics arrive on the home user channel, so they name home sessions.
    let live_models: HashMap<SessionKey, String> = ws_hook
        .recent_turn_metrics
        .iter()
        .filter_map(|m| {
            m.model
                .clone()
                .map(|model| (SessionKey::home(m.session_id), model))
        })
        .collect();

    // Per-session context-window fill from the dedicated durable latest-value
    // map. Rows without a usable window never erase a prior known gauge.
    let context_fractions: HashMap<SessionKey, f64> = ws_hook
        .latest_session_metrics
        .iter()
        .filter_map(|(key, m)| m.context_fraction().map(|frac| (*key, frac)))
        .collect();

    let active_sessions: Vec<PortalSession> = {
        let mut sorted: Vec<PortalSession> = sessions.to_vec();
        // Overlay the live model onto the polled row so the watermark reflects
        // the current turn without waiting for the poll to catch up.
        for session in sorted.iter_mut() {
            if let Some(model) = live_models.get(&session.key) {
                session.info.last_model = Some(model.clone());
            }
        }
        // Total, deterministic order keyed down to the unique session id, so
        // the displayed order is a pure function of the session *set* and never
        // depends on the order `/api/sessions` happened to return (issue #1094).
        //
        // When the "group rail by host" pref is on we swap in the host-first
        // comparator. Both are *total* orders over the same vec, and this vec is
        // the single source of truth for focus resolution, nav-mode numbering,
        // and `j`/`k` traversal — so the logical order always matches the
        // visible top-to-bottom rail (grouped when the pref is on). The rail's
        // host headers are inserted purely visually and carry no display index.
        if ui_state.group_by_host {
            session_order::sort_by_host(&mut sorted);
        } else {
            sorted.sort_by(|a, b| {
                a.key
                    .conn
                    .cmp(&b.key.conn)
                    .then_with(|| session_order::session_display_cmp(a, b))
            });
        }
        sorted
    };

    let effective_hidden_sessions =
        session_order::effective_hidden_sessions(&active_sessions, &session_state.hidden_sessions);

    let focus = use_dashboard_focus(
        active_sessions.clone(),
        effective_hidden_sessions.clone(),
        loading,
        is_mobile_dashboard,
        session_state.clone(),
    );

    // Working groups. An open group shows its lead's
    // already-mounted session view beside a card per worker. Opening a card,
    // or focusing any session other than the lead, leaves the group view.
    let groups_on = *working_groups_enabled;
    let working_groups = use_working_groups(groups_on);
    let open_group_id = use_state(|| None::<Uuid>);
    let group_dialog = use_state(|| None::<GroupDialog>);
    let open_group = groups_on
        .then(|| {
            working_groups
                .groups
                .iter()
                .find(|g| Some(g.id) == *open_group_id)
                .cloned()
        })
        .flatten();
    let group_view = open_group.is_some();
    let group_lead: Option<SessionKey> = open_group
        .as_ref()
        .and_then(|group| group.lead())
        .map(|lane| SessionKey::home(lane.session_id))
        .filter(|key| active_sessions.iter().any(|s| s.key == *key));
    // Opening a group focuses its lead once the lead is listed; a lead just
    // launched from the group dialog is only listed after the next poll.
    let focus_lead_pending = use_mut_ref(|| false);
    let group_open_count = use_state(|| 0u32);
    {
        let session_state = session_state.clone();
        let pending = focus_lead_pending.clone();
        let on_select = focus.on_select_session.clone();
        let active_sessions = active_sessions.clone();
        let leadless = open_group.as_ref().is_some_and(|g| g.lead().is_none());
        use_effect_with(
            (group_lead, leadless, *group_open_count),
            move |(lead, leadless, _)| {
                if *leadless {
                    pending.replace(false);
                }
                if let Some(lead) = lead {
                    session_state.dispatch(DashboardSessionAction::Activate(*lead));
                    if pending.replace(false) && session_state.focused_id != Some(*lead) {
                        if let Some(index) = active_sessions.iter().position(|s| s.key == *lead) {
                            on_select.emit(index);
                        }
                    }
                }
            },
        );
    }
    // Focusing anything but the lead (the rail, keyboard nav, a card) shows
    // that session in the normal view.
    {
        let open_group_id = open_group_id.clone();
        let pending = focus_lead_pending.clone();
        use_effect_with(session_state.focused_id, move |focused| {
            if open_group_id.is_some() && !*pending.borrow() && *focused != group_lead {
                open_group_id.set(None);
            }
        });
    }
    let on_open_group = {
        let open_group_id = open_group_id.clone();
        let pending = focus_lead_pending.clone();
        let group_open_count = group_open_count.clone();
        Callback::from(move |id: Option<Uuid>| {
            *pending.borrow_mut() = id.is_some();
            open_group_id.set(id);
            group_open_count.set(group_open_count.wrapping_add(1));
        })
    };
    let on_select_rail_session = {
        let open_group_id = open_group_id.clone();
        let pending = focus_lead_pending.clone();
        let on_select = focus.on_select_session.clone();
        Callback::from(move |index: usize| {
            pending.replace(false);
            open_group_id.set(None);
            on_select.emit(index);
        })
    };
    let on_open_worker = {
        let active_sessions = active_sessions.clone();
        let on_select = on_select_rail_session.clone();
        Callback::from(move |key: SessionKey| {
            if let Some(index) = active_sessions.iter().position(|s| s.key == key) {
                on_select.emit(index);
            }
        })
    };
    // A group deleted in another tab returns its editor to the manager.
    let editing_group = match *group_dialog {
        Some(GroupDialog::Create) => Some(None),
        Some(GroupDialog::Edit(id)) => working_groups.groups.iter().find(|g| g.id == id).map(Some),
        _ => None,
    };
    let on_group_saved = {
        let group_dialog = group_dialog.clone();
        let refresh = working_groups.refresh.clone();
        let on_open_group = on_open_group.clone();
        let open_group_id = open_group_id.clone();
        Callback::from(move |saved: Option<Uuid>| {
            let deleted_open_group =
                matches!(*group_dialog, Some(GroupDialog::Edit(id)) if Some(id) == *open_group_id);
            group_dialog.set(None);
            refresh.emit(());
            if saved.is_some() || deleted_open_group {
                on_open_group.emit(saved);
            }
        })
    };

    // Follow query changes as well as initial mount: notification taps now
    // route within the running app. Keep the target until sessions finish
    // loading, and only select a session the home portal made accessible.
    let navigator = use_navigator();
    let location = use_location();
    let route = use_route::<Route>();
    let depth = location
        .as_ref()
        .and_then(|loc| loc.state::<DashboardDepth>())
        .map_or(0, |d| d.0);
    let deep_link_target = location
        .filter(|_| route == Some(Route::Dashboard))
        .and_then(|loc| loc.query::<DeepLinkQuery>().ok())
        .and_then(|q| q.session)
        .and_then(|s| Uuid::parse_str(&s).ok())
        .map(SessionKey::home);
    {
        let on_select = on_select_rail_session.clone();
        let navigator = navigator.clone();
        let ui_state = ui_state.clone();
        use_effect_with(
            (active_session_ids(&active_sessions), deep_link_target),
            move |(session_ids, target)| {
                if let Some(target_id) = *target {
                    if let Some(index) = session_ids.iter().position(|id| *id == target_id) {
                        on_select.emit(index);
                        ui_state.dispatch(DashboardUiAction::DismissOverlays);
                        if let Some(navigator) = navigator {
                            navigator.replace(&crate::Route::Dashboard);
                        }
                    }
                }
                || ()
            },
        );
    }

    // `?`: open the keyboard-shortcuts help overlay.
    let on_show_help = {
        let ui_state = ui_state.clone();
        Callback::from(move |()| ui_state.dispatch(DashboardUiAction::ShowHelp))
    };

    // Close a session. Shared by the rail context menu, the nav-mode `d`
    // shortcut and the mobile list. The rail menu confirms this itself (click
    // once to arm, again to fire), so there is no modal round-trip; the pill
    // leaves the rail when the refresh lands.
    let session_close =
        super::session_close::use_session_close(sessions.clone(), sessions_hook.refresh.clone());
    let on_delete = session_close.on_delete.clone();

    // Open a new session (launch dialog). Shared by the nav-mode `n` shortcut.
    let on_new_session = {
        let ui_state = ui_state.clone();
        Callback::from(move |()| ui_state.dispatch(DashboardUiAction::ToggleLaunchDialog))
    };

    // Use the keyboard navigation hook
    // Toggle a session between hidden ("collapsed") and shown. Shared by the
    // rail kebab menu and the nav-mode `c` shortcut; persists to localStorage.
    let on_toggle_hidden = {
        let session_state = session_state.clone();
        Callback::from(move |session_id: SessionKey| {
            let hidden = !session_state.hidden_sessions.contains(&session_id);
            let mut set = session_state.hidden_sessions.clone();
            if hidden {
                set.insert(session_id);
            } else {
                set.remove(&session_id);
            }
            save_hidden_sessions(&set, home_user);
            session_state.dispatch(DashboardSessionAction::SetHidden { session_id, hidden });
        })
    };

    // A leadless group shows cards only; a previously focused conversation
    // stays mounted behind it and must not receive session shortcuts.
    let conversation_index = if group_view {
        group_lead.and_then(|lead| active_sessions.iter().position(|s| s.key == lead))
    } else {
        active_sessions
            .get(focus.focused_index)
            .map(|_| focus.focused_index)
    };
    let interrupt = if conversation_index.is_some() {
        focus.on_interrupt.clone()
    } else {
        Callback::noop()
    };
    let keyboard_nav = use_keyboard_nav(KeyboardNavConfig {
        sessions: if conversation_index.is_some() {
            active_sessions.clone()
        } else {
            Vec::new()
        },
        focused_index: conversation_index.unwrap_or_default(),
        hidden_sessions: effective_hidden_sessions.clone(),
        on_select: on_select_rail_session.clone(),
        on_activate: focus.on_activate.clone(),
        on_show_help,
        on_new_session: on_new_session.clone(),
        on_delete: on_delete.clone(),
        on_jump_to_latest: focus.on_jump_to_latest.clone(),
        on_interrupt: interrupt.clone(),
        on_toggle_hidden: on_toggle_hidden.clone(),
    });

    // Ctrl+Z interrupt: a window capture-phase listener so it fires in every
    // mode (edit, nav, vim NORMAL/INSERT) and can't be swallowed by vim's `c`.
    use_interrupt_hotkey(interrupt);

    let close_help = {
        let ui_state = ui_state.clone();
        Callback::from(move |_: ()| ui_state.dispatch(DashboardUiAction::CloseHelp))
    };

    let open_panel = |destination: Route| {
        let navigator = navigator.clone();
        Callback::from(move |_: MouseEvent| {
            if let Some(nav) = &navigator {
                nav.push_with_state(&destination, DashboardDepth(1));
            }
        })
    };
    let go_to_admin = open_panel(Route::Admin);
    let go_to_settings = open_panel(Route::Settings);
    let go_to_history = open_panel(Route::History);
    let close_panel = {
        let navigator = navigator.clone();
        Callback::from(move |()| {
            if let Some(nav) = &navigator {
                nav.go(-depth);
            }
        })
    };
    let open_history_session = {
        let navigator = navigator.clone();
        Callback::from(move |(user, session)| {
            if let Some(nav) = &navigator {
                nav.push_with_state(
                    &Route::HistorySession { user, session },
                    DashboardDepth(depth + 1),
                );
            }
        })
    };
    let close_history_session = {
        let navigator = navigator.clone();
        Callback::from(move |()| {
            if let Some(nav) = &navigator {
                nav.back();
            }
        })
    };
    // A restore from the history overlay lands on the restored session.
    let on_history_restored = {
        let close_panel = close_panel.clone();
        let session_state = session_state.clone();
        let refresh = sessions_hook.refresh.clone();
        Callback::from(move |session_id: Uuid| {
            refresh.emit(());
            close_panel.emit(());
            session_state.dispatch(DashboardSessionAction::FocusAndActivate(SessionKey::home(
                session_id,
            )));
        })
    };

    let settings_open = route == Some(Route::Settings);
    let was_settings_open = use_mut_ref(|| false);
    {
        let ui_state = ui_state.clone();
        let waiting_outline = waiting_outline.clone();
        let working_pulse = working_pulse.clone();
        let pill_width = pill_width.clone();
        let side_rail_width = side_rail_width.clone();
        let reading_width = reading_width.clone();
        let working_groups_enabled = working_groups_enabled.clone();
        use_effect_with(settings_open, move |open| {
            let previous = was_settings_open.replace(*open);
            if previous && !*open {
                // The Appearance panel may have changed this; re-sync from
                // localStorage so the dashboard picks up the new value when
                // the user navigates back.
                ui_state.dispatch(DashboardUiAction::SetRailPosition(load_rail_position()));
                ui_state.dispatch(DashboardUiAction::SetGroupByHost(load_group_by_host()));
                waiting_outline.set(super::load_waiting_outline());
                working_pulse.set(super::load_working_pulse());
                pill_width.set(load_pill_width());
                side_rail_width.set(load_side_rail_width());
                reading_width.set(load_reading_width());
                working_groups_enabled.set(load_working_groups_enabled());
            }
        });
    }

    let do_logout = Callback::from(move |_| utils::logout());

    // Leave session callbacks
    let on_leave = {
        let ui_state = ui_state.clone();
        Callback::from(move |session_id: SessionKey| {
            ui_state.dispatch(DashboardUiAction::RequestLeave(session_id));
        })
    };

    let on_cancel_leave = {
        let ui_state = ui_state.clone();
        Callback::from(move |_| {
            ui_state.dispatch(DashboardUiAction::ClearPendingLeave);
        })
    };

    let on_confirm_leave = {
        let ui_state = ui_state.clone();
        let refresh = sessions_hook.refresh.clone();
        let sessions = sessions.clone();
        Callback::from(move |_| {
            if let Some(key) = ui_state.pending_leave {
                let Some(portal) = find_session(&sessions, key).map(|s| s.portal.clone()) else {
                    ui_state.dispatch(DashboardUiAction::ClearPendingLeave);
                    return;
                };
                let refresh = refresh.clone();
                let ui_state = ui_state.clone();
                let user_id = portal.account_id();
                spawn_local(async move {
                    if let Some(user_id) = user_id {
                        let path = format!("/api/sessions/{}/members/{}", key.id, user_id);
                        match portal.delete(&path).send().await {
                            Ok(response) if response.status() == 204 => {
                                refresh.emit(());
                            }
                            Ok(response) => {
                                log::error!(
                                    "Failed to leave session: status {}",
                                    response.status()
                                );
                            }
                            Err(e) => {
                                log::error!("Failed to leave session: {:?}", e);
                            }
                        }
                    } else {
                        log::error!("Failed to get current user ID for leave");
                    }
                    ui_state.dispatch(DashboardUiAction::ClearPendingLeave);
                });
            }
        })
    };

    let toggle_header_collapsed = {
        let ui_state = ui_state.clone();
        Callback::from(move |_: MouseEvent| {
            save_header_collapsed(!ui_state.header_collapsed);
            ui_state.dispatch(DashboardUiAction::ToggleHeaderCollapsed);
        })
    };

    let toggle_launch_dialog = {
        let ui_state = ui_state.clone();
        Callback::from(move |_: MouseEvent| {
            ui_state.dispatch(DashboardUiAction::ToggleLaunchDialog);
        })
    };

    let on_launch_close = {
        let ui_state = ui_state.clone();
        Callback::from(move |_| {
            ui_state.dispatch(DashboardUiAction::CloseLaunchDialog);
        })
    };

    // The launch dialog launches on the home portal.
    let on_launch_success = {
        let session_state = session_state.clone();
        Callback::from(move |session_id: Uuid| {
            session_state.dispatch(DashboardSessionAction::FocusAndActivate(SessionKey::home(
                session_id,
            )));
        })
    };

    // Session state callbacks
    // `on_connected_change`, `on_activity`, `on_agent_message` and
    // `on_branch_change` are props of every mounted `SessionView`. A fresh
    // `Callback` never compares equal, so building them per render made every
    // dashboard render (one per message, via `on_activity`'s consumers)
    // re-render every open session. Memoize them on what they capture.
    let on_connected_change = {
        let dispatcher = session_state.dispatcher();
        use_callback(
            (),
            move |(session_id, connected): (SessionKey, bool), ()| {
                dispatcher.dispatch(DashboardSessionAction::SetConnected {
                    session_id,
                    connected,
                });
            },
        )
    };

    let on_stop = {
        let sessions = sessions.clone();
        Callback::from(move |key: SessionKey| {
            let Some(portal) = find_session(&sessions, key).map(|s| s.portal.clone()) else {
                return;
            };
            if !portal.can_write() {
                return;
            }
            spawn_local(async move {
                let path = format!("/api/sessions/{}/stop", key.id);
                match portal.post(&path).send().await {
                    Ok(resp) if resp.status() == 202 => {
                        log::info!("Stop request sent for session {}", key.id);
                    }
                    Ok(resp) => {
                        log::error!("Failed to stop session: status {}", resp.status());
                    }
                    Err(e) => {
                        log::error!("Failed to stop session: {:?}", e);
                    }
                }
            });
        })
    };

    let on_toggle_pause = {
        let refresh = sessions_hook.refresh.clone();
        let session_state = session_state.clone();
        let sessions = sessions.clone();
        Callback::from(move |(session_id, pause): (SessionKey, bool)| {
            let Some(portal) = find_session(&sessions, session_id).map(|s| s.portal.clone()) else {
                return;
            };
            if !portal.can_write() {
                return;
            }
            let refresh = refresh.clone();
            let session_state = session_state.clone();
            spawn_local(async move {
                let action = if pause { "pause" } else { "resume" };
                let path = format!("/api/sessions/{}/{}", session_id.id, action);
                match portal.post(&path).send().await {
                    Ok(resp) if resp.status() == 202 => {
                        let mut set = session_state.hidden_sessions.clone();
                        if pause {
                            set.insert(session_id);
                        } else {
                            set.remove(&session_id);
                        }
                        save_hidden_sessions(&set, home_user);
                        session_state.dispatch(DashboardSessionAction::SetHidden {
                            session_id,
                            hidden: pause,
                        });
                        refresh.emit(());
                    }
                    Ok(resp) => {
                        log::error!(
                            "Failed to {} session {}: status {}",
                            action,
                            session_id.id,
                            resp.status()
                        );
                    }
                    Err(e) => {
                        log::error!("Failed to {} session {}: {:?}", action, session_id.id, e);
                    }
                }
            });
        })
    };

    let on_toggle_inactive_hidden = {
        let ui_state = ui_state.clone();
        Callback::from(move |_: MouseEvent| {
            let new_val = !ui_state.inactive_hidden;
            save_inactive_hidden(new_val);
            ui_state.dispatch(DashboardUiAction::SetInactiveHidden(new_val));
        })
    };

    let on_activity = use_callback(
        (*activity_timestamps).clone(),
        move |(session_id, tag, timestamp): (
            SessionKey,
            crate::pages::dashboard::session_view::ActivityTag,
            f64,
        ),
              activity_timestamps| {
            activity_timestamps.push(session_id, tag, timestamp);
        },
    );

    let on_agent_message = use_callback(
        (*agent_message_broadcasts).clone(),
        move |(from_session_id, to_session_id, timestamp): (SessionKey, SessionKey, f64),
              broadcasts| {
            broadcasts.push(AgentMessageBroadcast {
                from_session_id,
                to_session_id,
                timestamp,
            });
        },
    );

    let on_branch_change = use_callback(
        (sessions_hook.set_sessions.clone(), sessions.clone()),
        move |(session_id, branch, pr_url, repo_url, open_prs): (
            SessionKey,
            Option<String>,
            Option<String>,
            Option<String>,
            Vec<shared::PrRef>,
        ),
              (set_sessions, sessions)| {
            let mut updated = sessions.clone();
            if let Some(session) = updated.iter_mut().find(|s| s.key == session_id) {
                session.info.git_branch = branch;
                session.info.pr_url = pr_url;
                session.info.repo_url = repo_url;
                session.info.open_prs = open_prs;
            }
            set_sessions.emit(updated);
        },
    );

    let attention = super::attention::use_attention(
        distinct_portals(home_portal.clone(), &sessions),
        active_sessions.clone(),
        if group_view {
            group_lead
        } else {
            session_state.focused_id
        },
    );
    // Desktop tabs and the title use the same durable receipts as the mobile
    // queue. A historical turn ending is not evidence of an unread response;
    // rehydrating transcripts after reload must never recreate that flag.
    let effective_awaiting: HashSet<SessionKey> = active_sessions
        .iter()
        .filter(|session| {
            attention
                .rows
                .get(&session.key)
                .is_some_and(shared::api::SessionAttention::ready)
        })
        .map(|session| session.key)
        .collect();
    let down_members: std::collections::HashMap<_, _> = active_sessions
        .iter()
        .filter_map(|session| {
            let info = &session.info;
            if info.paused || info.status == shared::SessionStatus::Replaced {
                return None;
            }
            let reason = if let Some(failure) = ws_hook.session_failures.get(&session.key) {
                failure.message()
            } else if attention
                .rows
                .get(&session.key)
                .map_or(info.status == shared::SessionStatus::Disconnected, |row| {
                    !row.connected
                })
            {
                "Disconnected".to_owned()
            } else {
                return None;
            };
            Some((session.key, format!("{}: {reason}", info.session_name)))
        })
        .collect();
    let working_sessions: HashSet<_> = active_sessions
        .iter()
        .filter(|session| {
            !session.info.paused
                && attention
                    .rows
                    .get(&session.key)
                    .is_some_and(|row| row.connected && row.working && !row.needs_approval)
        })
        .map(|session| session.key)
        .collect();
    let waiting_count = effective_awaiting
        .iter()
        .filter(|id| !effective_hidden_sessions.contains(id))
        .count();
    // SessionView creation starts its REST history query and then its websocket
    // subscription. This order is deliberately independent of the pill order:
    // new views are created focused session first, then the sessions the user
    // most recently messaged before colder background sessions. Views already
    // mounted keep their DOM position (see `session_order::stable_view_order`).
    // Read per render so the hint bar follows a change made in Settings.
    let nav_mode_shortcut = load_nav_mode_shortcut();
    let session_view_order: Vec<usize> = if active_sessions.is_empty() {
        Vec::new()
    } else if is_mobile_dashboard {
        session_state
            .focused_id
            .and_then(|focused_id| {
                active_sessions
                    .iter()
                    .position(|session| session.key == focused_id)
            })
            .into_iter()
            .collect()
    } else {
        let focused_index = focus.focused_index.min(active_sessions.len() - 1);
        let mut indices = Vec::with_capacity(active_sessions.len());
        indices.push(focused_index);
        let mut background: Vec<usize> = (0..active_sessions.len())
            .filter(|index| *index != focused_index)
            .collect();
        background.sort_by(|a, b| {
            session_order::history_hydration_cmp(&active_sessions[*a], &active_sessions[*b])
        });
        indices.extend(background);
        let priority: Vec<SessionKey> = indices
            .iter()
            .map(|&index| active_sessions[index].key)
            .collect();
        let order = session_order::stable_view_order(&view_dom_order.borrow(), &priority);
        let index_of: HashMap<SessionKey, usize> = indices
            .iter()
            .map(|&index| (active_sessions[index].key, index))
            .collect();
        let indices = order.iter().map(|key| index_of[key]).collect();
        *view_dom_order.borrow_mut() = order;
        indices
    };

    // Update browser tab title
    {
        let app_title = app_title.clone();
        use_effect_with((waiting_count, app_title.clone()), move |(count, title)| {
            if let Some(window) = web_sys::window() {
                if let Some(document) = window.document() {
                    let new_title = if *count > 0 {
                        format!("({}) {}", count, title)
                    } else {
                        title.clone()
                    };
                    document.set_title(&new_title);
                }
            }
            || ()
        });
    }

    let on_mobile_select = {
        let sessions = active_sessions.clone();
        let hidden = session_state.hidden_sessions.clone();
        let select = on_select_rail_session.clone();
        let pause = on_toggle_pause.clone();
        let toggle = on_toggle_hidden.clone();
        Callback::from(move |index: usize| {
            if let Some(entry) = sessions.get(index) {
                if entry.info.paused {
                    pause.emit((entry.key, false));
                } else if hidden.contains(&entry.key) {
                    toggle.emit(entry.key);
                }
                select.emit(index);
            }
        })
    };

    html! {
        <div class={classes!("focus-flow-container", waiting_outline.then_some("show-waiting-outline"))} style={super::working_pulse_style(*working_pulse)} onkeydown={keyboard_nav.on_keydown.clone()} tabindex="0">
            if let Some(registry) = &federation {
                if !registry.rows.is_empty() {
                    <aside class="linked-connections" aria-label="Linked portal connections">
                        { for registry.rows.iter().map(|row| html! {
                            <div class="linked-connection-status"><strong>{&row.origin}</strong>{" · "}{&row.email}{" — "}{row.display_status()}</div>
                        }) }
                    </aside>
                }
            }

            // Update-available banner (post-reconnect, server version advanced)
            // is independent of connection health: a newer version is not proof
            // that this browser is still connected.
            {
                if let Some(version) = update_available.as_ref() {
                    let on_reload = Callback::from(|_: MouseEvent| {
                        if let Some(window) = web_sys::window() {
                            let _ = window.location().reload();
                        }
                    });
                    html! {
                        <div class="update-available-banner" role="status">
                            <span class="update-banner-text">
                                { format!("New version available: v{version}") }
                            </span>
                            <button
                                class="update-banner-button"
                                onclick={on_reload}
                                aria-label={format!("Reload to v{version}")}
                            >
                                { format!("Reload to v{version}") }
                            </button>
                        </div>
                    }
                } else {
                    html! {}
                }
            }
            {
                if let Some(reason) = server_shutdown_reason.as_ref() {
                    html! {
                        <div class="server-shutdown-banner" role="status">
                            <span class="shutdown-banner-dot" aria-hidden="true"></span>
                            <span class="shutdown-banner-text">
                                { format!("Server restarting ({reason}) — reconnecting…") }
                            </span>
                        </div>
                    }
                } else if sessions_hook.home_unreachable {
                    html! {
                        <div class="server-shutdown-banner" role="status">
                            <span class="shutdown-banner-dot" aria-hidden="true"></span>
                            <span class="shutdown-banner-text">
                                { "Can't reach the server — reconnecting… Sending is paused until it's back." }
                            </span>
                        </div>
                    }
                } else {
                    html! {}
                }
            }

            { session_close.banner.clone() }

            // Header. The collapse toggle shrinks it to a slim full-width
            // pull strip (title and actions hidden) for vertical space —
            // most valuable on phones, available everywhere.
            <header class={classes!(
                "focus-flow-header",
                ui_state.header_collapsed.then_some("collapsed"),
            )}>
                <h1>{ app_title.clone() }</h1>
                <div class="header-actions">
                    {
                        // Machine stats are a desktop affordance; phones get the header space back.
                        if is_mobile_dashboard {
                            html! {}
                        } else {
                            html! { <ServiceMonitor services={ws_hook.service_stats.clone()} cpu_history={ws_hook.service_cpu_history.clone()} /> }
                        }
                    }
                    <button
                        class={classes!("new-session-button", if ui_state.show_launch_dialog { "active" } else { "" })}
                        onclick={toggle_launch_dialog.clone()}
                        title={if ui_state.show_launch_dialog { "Close" } else { "Launch a session or install agent-portal" }}
                    >
                        {
                            if ui_state.show_launch_dialog {
                                "Close"
                            } else if is_mobile_dashboard {
                                "+ New"
                            } else {
                                "+ Launch Session"
                            }
                        }
                    </button>
                    if groups_on && !is_mobile_dashboard {
                        <button type="button" class="header-button" aria-haspopup="dialog"
                            onclick={{ let group_dialog = group_dialog.clone(); Callback::from(move |_| group_dialog.set(Some(GroupDialog::Manage))) }}>
                            { "Edit groups" }
                        </button>
                    }
                    {
                        if is_admin {
                            html! {
                                <button class="header-button" onclick={go_to_admin.clone()}>
                                    { "Admin" }
                                </button>
                            }
                        } else {
                            html! {}
                        }
                    }
                    // History reads from the long-term archive; when archiving
                    // is disabled the page can only 404, so hide the entry
                    // rather than lead the user to a confusing error. (Config's
                    // `archive_enabled` comes from `/api/config`.)
                    {
                        if archive_enabled {
                            html! {
                                <button class="header-button" onclick={go_to_history.clone()}>
                                    { "History" }
                                </button>
                            }
                        } else {
                            html! {}
                        }
                    }
                    <button class="header-button" onclick={go_to_settings.clone()}>
                        { "Settings" }
                    </button>
                    <button class="header-button logout" onclick={do_logout.clone()}>
                        { "Logout" }
                    </button>
                </div>
                <button
                    class="header-collapse-toggle"
                    onclick={toggle_header_collapsed}
                    title={if ui_state.header_collapsed { "Expand header" } else { "Collapse header" }}
                    aria-label={if ui_state.header_collapsed { "Expand header" } else { "Collapse header" }}
                >
                    { if ui_state.header_collapsed { "▾" } else { "▴" } }
                </button>
            </header>

            // Launch session dialog
            if ui_state.show_launch_dialog {
                <LaunchDialog
                    on_close={on_launch_close.clone()}
                    on_launched={on_launch_success.clone()}
                    launcher_refresh={ws_hook.launcher_event_counter}
                />
            }

            if groups_on && group_dialog.is_some() {
                if let Some(group) = editing_group {
                    <GroupEditor
                        group={group.cloned()}
                        groups={working_groups.groups.clone()}
                        sessions={active_sessions.clone()}
                        launcher_refresh={ws_hook.launcher_event_counter}
                        on_close={{ let dialog = group_dialog.clone(); Callback::from(move |()| dialog.set(Some(GroupDialog::Manage))) }}
                        on_saved={on_group_saved.clone()}
                    />
                } else {
                    <GroupManager
                        groups={working_groups.groups.clone()}
                        on_close={{ let dialog = group_dialog.clone(); Callback::from(move |()| dialog.set(None)) }}
                        on_choose={{ let dialog = group_dialog.clone(); Callback::from(move |choice| dialog.set(Some(choice))) }}
                    />
                }
            }

            if loading {
                <div class="loading">
                    <div class="spinner"></div>
                    <p>{ "Loading sessions..." }</p>
                </div>
            } else if active_sessions.is_empty() && (!groups_on || working_groups.groups.is_empty()) {
                <div class="onboarding-container">
                    <OnboardingTutorial on_open_launch={on_new_session.clone()} />
                </div>
            } else {
                <>
                    <div class={classes!(
                        "dashboard-body",
                        ui_state.rail_position.body_class(),
                        if is_mobile_dashboard { Some("mobile-session-mode") } else { None },
                    )} style={format!(
                        "--session-pill-min-width: {}px; --side-rail-width: {}px; --reading-width: {}",
                        *pill_width,
                        *side_rail_width,
                        reading_width_css(*reading_width),
                    )}>
                    // Session Rail
                    if !is_mobile_dashboard {
                    <SessionRail approval_members={active_sessions.iter().filter(|s| attention.rows.get(&s.key).is_some_and(|a| a.needs_approval)).map(|s| (s.key,s.info.session_name.clone())).collect::<HashMap<_,_>>()} down_members={down_members.clone()}
                        on_renamed={sessions_hook.refresh.clone()}
                        sessions={active_sessions.clone()}
                        focused_index={focus.focused_index}
                        awaiting_sessions={effective_awaiting.clone()} working_sessions={working_sessions.clone()}
                        hidden_sessions={effective_hidden_sessions.clone()}
                        inactive_hidden={ui_state.inactive_hidden}
                        group_by_host={ui_state.group_by_host}
                        connected_sessions={session_state.connected_sessions.clone()}
                        nav_mode={keyboard_nav.nav_mode}
                        activity_timestamps={(*activity_timestamps).clone()}
                        context_fractions={context_fractions.clone()}
                        progress_fractions={ws_hook.session_progress.clone()}
                        broadcasts={(*agent_message_broadcasts).clone()}
                        rail_position={ui_state.rail_position}
                        server_version={server_version.clone()}
                        on_select={on_select_rail_session.clone()}
                        groups={working_groups.groups.clone()}
                        open_group={open_group.as_ref().map(|g| g.id)}
                        on_open_group={on_open_group.clone()}
                        on_leave={on_leave.clone()}
                        on_delete={on_delete.clone()}
                        archive_enabled={archive_enabled}
                        on_toggle_hidden={on_toggle_hidden.clone()}
                        on_toggle_inactive_hidden={on_toggle_inactive_hidden.clone()}
                        on_stop={on_stop.clone()}
                        on_toggle_pause={on_toggle_pause.clone()}
                    />
                    }

                    // Session views
                    <div class={classes!(
                        "session-views-container",
                        if keyboard_nav.nav_mode { Some("nav-mode") } else { None },
                        if is_mobile_dashboard && !group_view && session_state.focused_id.is_none() {
                            Some("mobile-empty")
                        } else {
                            None
                        },
                        group_view.then_some("group-mode"),
                        (group_view && group_lead.is_none()).then_some("group-leadless"),
                    )}>
                        if active_sessions.is_empty() && !group_view {
                            <div class="onboarding-container">
                                <OnboardingTutorial on_open_launch={on_new_session.clone()} />
                            </div>
                        }
                        {
                            match &open_group {
                                Some(group) => html! {
                                    <WorkerCards
                                        group={group.clone()}
                                        sessions={active_sessions.clone()}
                                        attention={attention.rows.clone()}
                                        on_open={on_open_worker.clone()}
                                        on_close={on_open_group.reform(|()| None)}
                                    />
                                },
                                None => html! {},
                            }
                        }
                        {
                            session_view_order.iter().filter_map(|&index| {
                                let session = active_sessions.get(index)?;
                                let is_focused = Some(index) == conversation_index;
                                let is_activated = session_state.activated_sessions.contains(&session.key);
                                Some(if is_activated {
                                    let visibility = if group_view {
                                        if is_focused { "group-lead focused" } else { "hidden" }
                                    } else if is_focused {
                                        "focused"
                                    } else {
                                        "hidden"
                                    };
                                    html! {
                                        <div
                                            key={session.key.to_string()}
                                            class={classes!("session-view-wrapper", visibility)}
                                        >
                                            <SessionView
                                                on_renamed={sessions_hook.refresh.clone()}
                                                session={session.info.clone()}
                                                portal={session.portal.clone()}
                                                focused={is_focused}
                                                wake_revision={ws_hook.wake_revision}
                                                history_revision={ws_hook.history_revision}
                                                attention={attention.rows.get(&session.key).cloned()}
                                                on_connected_change={on_connected_change.clone()}
                                                on_branch_change={on_branch_change.clone()}
                                                on_activity={on_activity.clone()}
                                                on_agent_message={on_agent_message.clone()}
                                                current_user_id={session.portal.account_id().map(|id| id.to_string())}
                                                interrupt_signal={focus.interrupt_signal}
                                                jump_to_latest_signal={focus.jump_to_latest_signal}
                                                stt_enabled={stt_enabled}
                                                failure={ws_hook.session_failures.get(&session.key).cloned()}
                                                on_dismiss_failure={ws_hook.dismiss_failure.clone()}
                                                on_agent_auth_changed={ws_hook.on_agent_auth_changed.clone()}
                                                launch_count={ws_hook.session_launches.get(&session.key).copied().unwrap_or_default()}
                                            />
                                        </div>
                                    }
                                } else {
                                    html! {
                                        <div
                                            key={session.key.to_string()}
                                            class="session-view-wrapper hidden"
                                        />
                                    }
                                })
                            }).collect::<Html>()
                        }
                    </div>
                    </div>

                    if is_mobile_dashboard {
                        <super::mobile_ready::MobileReady down_members={down_members} working_sessions={working_sessions} sessions={active_sessions.clone()} rows={attention.rows.clone()}
                            groups={working_groups.groups.clone()} open_group={open_group.as_ref().map(|g| g.id)}
                            on_open_group={on_open_group.clone()}
                            hidden={effective_hidden_sessions.clone()} focused={session_state.focused_id}
                            unavailable={attention.unavailable}
                            mutation_failed={attention.mutation_failed} toast={attention.toast} on_dismiss={attention.dismiss.clone()}
                            on_select={on_mobile_select} on_mute={attention.mute.clone()}
                            on_mark_read={attention.mark_read.clone()} on_settings={go_to_settings.clone()}
                            connected={session_state.connected_sessions.clone()}
                            archive_enabled={archive_enabled}
                            on_stop={on_stop.clone()} on_toggle_hidden={on_toggle_hidden.clone()}
                            on_toggle_pause={on_toggle_pause.clone()} on_leave={on_leave.clone()}
                            on_delete={on_delete.clone()} on_renamed={sessions_hook.refresh.clone()} />
                    }

                    // Keyboard hints
                    <div class={classes!("keyboard-hints", if keyboard_nav.nav_mode { Some("nav-mode") } else { None })}>
                        <div class="hints-content">
                            {
                                if keyboard_nav.nav_mode {
                                    html! {
                                        <>
                                            <span class="mode-indicator">{ "NAV" }</span>
                                            <span>{ "↑↓ hl = navigate" }</span>
                                            <span>{ "jk = scroll" }</span>
                                            <span>{ "gg = top" }</span>
                                            <span>{ "1-9 = select" }</span>
                                            <span>{ "w = next waiting" }</span>
                                            <span>{ "n = new" }</span>
                                            <span>{ "x = interrupt" }</span>
                                            <span>{ "Ctrl+Z = interrupt" }</span>
                                            <span>{ format!("Enter or {} = edit mode", nav_mode_shortcut.label()) }</span>
                                            <span>{ "? = shortcuts" }</span>
                                        </>
                                    }
                                } else {
                                    html! {
                                        <>
                                            <span>{ format!("{} = nav mode", nav_mode_shortcut.label()) }</span>
                                            <span>{ "Shift+Tab = next active" }</span>
                                            <span>{ "Ctrl+M = voice" }</span>
                                            <span>{ "Ctrl+Z = interrupt" }</span>
                                            <span>{ "Enter = send" }</span>
                                            <span>{ "? = shortcuts" }</span>
                                        </>
                                    }
                                }
                            }
                        </div>
                        <div class="hints-right">
                            <a
                                href="https://github.com/meawoppl/agent-portal/issues/new"
                                target="_blank"
                                rel="noopener noreferrer"
                                class="bug-report-link"
                            >
                                { "\u{1f41b}" }
                            </a>
                            if !server_version.is_empty() {
                                <span class="server-version">
                                    { format!("v{}", server_version) }
                                    // Short hash (links to the commit) + Pacific
                                    // build time for deploy tracing (#1386);
                                    // each shown only when the backend supplies
                                    // it, so an older server degrades cleanly.
                                    if !git_hash.is_empty() && git_hash != "unknown" {
                                        { " · " }
                                        <a
                                            class="build-hash"
                                            href={format!("https://github.com/meawoppl/agent-portal/commit/{git_hash}")}
                                            target="_blank"
                                            rel="noopener noreferrer"
                                        >{ git_hash.clone() }</a>
                                    }
                                    if !build_time.is_empty() && build_time != "unknown" {
                                        <span class="build-time">{ format!(" · {build_time}") }</span>
                                    }
                                </span>
                            }
                        </div>
                    </div>
                </>
            }

            // Admin modal — full-page overlay preserves dashboard state
            if route == Some(Route::Admin) {
                <div class="full-page-modal">
                    <AdminPage on_close={close_panel.clone()} current_user_id={current_user_id} />
                </div>
            }

            // Settings modal — full-page overlay preserves dashboard state
            if settings_open {
                <div class="full-page-modal">
                    <SettingsRoute />
                </div>
            }

            // History overlay — same full-page treatment as Settings, and it
            // hosts the transcript view too so opening one never leaves the
            // dashboard.
            if matches!(route, Some(Route::History | Route::HistorySession { .. })) {
                <div class="full-page-modal">
                    if let Some(Route::HistorySession { user, session }) = route.clone() {
                        // Keyed per transcript; see the `HistorySession` route.
                        <HistoryTranscriptPage
                            key={format!("{user}/{session}")}
                            user={user.clone()}
                            session={session.clone()}
                            on_back={close_history_session.clone()}
                            {current_user_id}
                            on_restored={on_history_restored.clone()}
                        />
                    } else {
                        <HistoryBrowserPage
                            on_close={close_panel.clone()}
                            on_open_session={open_history_session.clone()}
                        />
                    }
                </div>
            }

            // Keyboard shortcuts help overlay (press `?`)
            if ui_state.show_help {
                <HelpOverlay on_close={close_help.clone()} />
            }

            // Leave confirmation modal
            {
                if let Some(session_id) = ui_state.pending_leave {
                    let session_name = find_session(&sessions, session_id)
                        .map(|s| s.info.session_name.as_str())
                        .unwrap_or("this session");

                    html! {
                        <ConfirmModal
                            title="Leave Session?"
                            message={format!("Are you sure you want to leave \"{}\"?", session_name)}
                            warning="You will need to be re-invited to access this session again."
                            confirm_label="Leave"
                            style={ConfirmModalStyle::Danger}
                            on_confirm={on_confirm_leave.clone()}
                            on_cancel={on_cancel_leave.clone()}
                        />
                    }
                } else {
                    html! {}
                }
            }
        </div>
    }
}
