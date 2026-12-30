//! Dashboard page - Main session management interface

use super::chrome::{
    render_dashboard_header, render_keyboard_hints, render_route_and_modal_overlays,
    render_status_banners, DashboardHeaderView, DashboardOverlaysView,
};
use super::page_bootstrap::use_dashboard_bootstrap;
use super::page_focus::use_dashboard_focus;
use super::page_state::{
    active_session_ids, DashboardSessionAction, DashboardSessionState, DashboardUiAction,
    DashboardUiState,
};
use super::prefs::{use_dashboard_prefs, use_mobile_dashboard};
use super::session_actions::{
    distinct_portals, use_dashboard_session_actions, SessionActionsConfig,
};
use super::session_order;
use super::session_rail::{ActivityRef, BroadcastRef, SessionRail};
use super::session_view::SessionView;
use super::types::{
    load_group_by_host, load_header_collapsed, load_hidden_sessions, load_inactive_hidden,
    load_nav_mode_shortcut, load_rail_position, save_header_collapsed, PortalSession,
};
use super::working_groups::{GroupDialog, GroupEditor, GroupManager, WorkerCards};
use super::working_groups_controller::use_working_groups_controller;
use crate::components::{LaunchDialog, OnboardingTutorial};
use crate::hooks::{
    use_client_websocket, use_interrupt_hotkey, use_keyboard_nav, use_sessions, KeyboardNavConfig,
};
use crate::portal_client::{use_portal, SessionKey};
use crate::utils;
use crate::{DashboardDepth, Route};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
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

/// Overlay live turn-metric models and sort sessions into a total,
/// deterministic display order matching the visible rail.
fn sort_active_sessions(
    sessions: &[PortalSession],
    live_models: &HashMap<SessionKey, String>,
    group_by_host: bool,
) -> Vec<PortalSession> {
    let mut sorted: Vec<PortalSession> = sessions.to_vec();
    for session in sorted.iter_mut() {
        if let Some(model) = live_models.get(&session.key) {
            session.info.last_model = Some(model.clone());
        }
    }
    if group_by_host {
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
}

/// Compute the stable DOM mounting order for `SessionView` instances so
/// already-mounted views keep their position while newly mounted views hydrate
/// focused-first.
fn compute_session_view_order(
    active_sessions: &[PortalSession],
    is_mobile_dashboard: bool,
    focused_id: Option<SessionKey>,
    focused_index: usize,
    view_dom_order: &RefCell<Vec<SessionKey>>,
) -> Vec<usize> {
    if active_sessions.is_empty() {
        return Vec::new();
    }
    if is_mobile_dashboard {
        return focused_id
            .and_then(|focused_id| {
                active_sessions
                    .iter()
                    .position(|session| session.key == focused_id)
            })
            .into_iter()
            .collect();
    }
    let focused_index = focused_index.min(active_sessions.len() - 1);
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
    let result = order.iter().map(|key| index_of[key]).collect();
    *view_dom_order.borrow_mut() = order;
    result
}

#[function_component(DashboardPage)]
pub fn dashboard_page() -> Html {
    let is_mobile_dashboard = use_mobile_dashboard();
    let sessions_hook = use_sessions();
    let sessions = sessions_hook.sessions.clone();
    let loading = sessions_hook.loading;

    let ws_hook = use_client_websocket();
    let federation = use_context::<crate::federation::Federation>();
    let home_portal = use_portal();
    let home_user = home_portal.account_id();
    let bootstrap = use_dashboard_bootstrap();
    // DOM order of the session-view wrappers from the previous render; see
    // `session_order::stable_view_order`.
    let view_dom_order = use_mut_ref(Vec::<SessionKey>::new);

    let navigator = use_navigator();
    let location = use_location();
    let route = use_route::<Route>();
    let settings_open = route == Some(Route::Settings);

    // Push-driven session refresh: the backend broadcasts
    // `ServerToClient::LaunchSessionResult` the moment the launcher's
    // proxy registers (or fails). Skip initial value 0 so mount does not
    // duplicate the hook's initial fetch.
    {
        let refresh = sessions_hook.refresh.clone();
        use_effect_with(ws_hook.launch_event_counter, move |&c| {
            if c > 0 {
                refresh.emit(());
            }
            || ()
        });
    }

    let ui_state = use_reducer_eq(|| {
        DashboardUiState::new(
            load_inactive_hidden(),
            load_rail_position(),
            load_group_by_host(),
            load_header_collapsed(),
        )
    });
    let prefs = use_dashboard_prefs(settings_open, ui_state.clone());
    // Focus is tracked by `session_id` (the source of truth), not by array
    // index — see `session_order` / issue #1094.
    let session_state =
        use_reducer_eq(|| DashboardSessionState::new(load_hidden_sessions(home_user)));
    // Activity buffer: mutations don't trigger page re-renders.
    // SessionRail reads this on its own 100 ms tick instead.
    let activity_timestamps = use_memo((), |_| ActivityRef::default());
    let agent_message_broadcasts = use_memo((), |_| BroadcastRef::default());

    let live_models: HashMap<SessionKey, String> = ws_hook
        .recent_turn_metrics
        .iter()
        .filter_map(|m| {
            m.model
                .clone()
                .map(|model| (SessionKey::home(m.session_id), model))
        })
        .collect();
    let context_fractions: HashMap<SessionKey, f64> = ws_hook
        .latest_session_metrics
        .iter()
        .filter_map(|(key, m)| m.context_fraction().map(|frac| (*key, frac)))
        .collect();

    let active_sessions = sort_active_sessions(&sessions, &live_models, ui_state.group_by_host);
    let effective_hidden_sessions =
        session_order::effective_hidden_sessions(&active_sessions, &session_state.hidden_sessions);

    let focus = use_dashboard_focus(
        active_sessions.clone(),
        effective_hidden_sessions.clone(),
        loading,
        is_mobile_dashboard,
        session_state.clone(),
    );

    let groups_on = prefs.working_groups_enabled;
    let groups_ctrl = use_working_groups_controller(
        groups_on,
        &active_sessions,
        session_state.clone(),
        focus.on_select_session.clone(),
    );

    // Follow query changes as well as initial mount: notification taps now
    // route within the running app.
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
        let on_select = groups_ctrl.on_select_rail_session.clone();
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
                            navigator.replace(&Route::Dashboard);
                        }
                    }
                }
                || ()
            },
        );
    }

    let session_close =
        super::session_close::use_session_close(sessions.clone(), sessions_hook.refresh.clone());
    let actions = use_dashboard_session_actions(SessionActionsConfig {
        sessions: sessions.clone(),
        home_user,
        refresh: sessions_hook.refresh.clone(),
        set_sessions: sessions_hook.set_sessions.clone(),
        ui_state: ui_state.clone(),
        session_state: session_state.clone(),
        activity_timestamps: (*activity_timestamps).clone(),
        agent_message_broadcasts: (*agent_message_broadcasts).clone(),
    });

    let on_show_help = {
        let ui_state = ui_state.clone();
        Callback::from(move |()| ui_state.dispatch(DashboardUiAction::ShowHelp))
    };
    let on_new_session = {
        let ui_state = ui_state.clone();
        Callback::from(move |()| ui_state.dispatch(DashboardUiAction::ToggleLaunchDialog))
    };

    // A leadless group shows cards only; a previously focused conversation
    // stays mounted behind it and must not receive session shortcuts.
    let conversation_index = if groups_ctrl.group_view {
        groups_ctrl
            .group_lead
            .and_then(|lead| active_sessions.iter().position(|s| s.key == lead))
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
        on_select: groups_ctrl.on_select_rail_session.clone(),
        on_activate: focus.on_activate.clone(),
        on_show_help,
        on_new_session: on_new_session.clone(),
        on_delete: session_close.on_delete.clone(),
        on_jump_to_latest: focus.on_jump_to_latest.clone(),
        on_interrupt: interrupt.clone(),
        on_toggle_hidden: actions.on_toggle_hidden.clone(),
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

    let do_logout = Callback::from(move |_| utils::logout());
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
    let on_launch_success = {
        let session_state = session_state.clone();
        Callback::from(move |session_id: Uuid| {
            session_state.dispatch(DashboardSessionAction::FocusAndActivate(SessionKey::home(
                session_id,
            )));
        })
    };

    let attention = super::attention::use_attention(
        distinct_portals(home_portal.clone(), &sessions),
        active_sessions.clone(),
        if groups_ctrl.group_view {
            groups_ctrl.group_lead
        } else {
            session_state.focused_id
        },
    );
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
    let approval_members: HashMap<_, _> = active_sessions
        .iter()
        .filter(|session| {
            attention
                .rows
                .get(&session.key)
                .is_some_and(|row| row.needs_approval)
        })
        .map(|session| (session.key, session.info.session_name.clone()))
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

    // Read per render so the hint bar follows a change made in Settings.
    let nav_mode_shortcut = load_nav_mode_shortcut();
    let session_view_order = compute_session_view_order(
        &active_sessions,
        is_mobile_dashboard,
        session_state.focused_id,
        focus.focused_index,
        &view_dom_order,
    );

    // Update browser tab title
    {
        let app_title = bootstrap.app_title.clone();
        use_effect_with((waiting_count, app_title), move |(count, title)| {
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
        let select = groups_ctrl.on_select_rail_session.clone();
        let pause = actions.on_toggle_pause.clone();
        let toggle = actions.on_toggle_hidden.clone();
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

    let open_group_manager = {
        let group_dialog = groups_ctrl.group_dialog.clone();
        Callback::from(move |_| group_dialog.set(Some(GroupDialog::Manage)))
    };

    html! {
        <div
            class={classes!("focus-flow-container", prefs.waiting_outline.then_some("show-waiting-outline"))}
            style={super::working_pulse_style(prefs.working_pulse)}
            onkeydown={keyboard_nav.on_keydown.clone()}
            tabindex="0"
        >
            { render_status_banners(
                federation.as_ref(),
                ws_hook.update_available.as_deref(),
                ws_hook.shutdown_reason.as_deref(),
                sessions_hook.home_unreachable,
                session_close.banner.clone(),
            ) }

            { render_dashboard_header(DashboardHeaderView {
                app_title: &bootstrap.app_title,
                header_collapsed: ui_state.header_collapsed,
                is_mobile_dashboard,
                show_launch_dialog: ui_state.show_launch_dialog,
                groups_on,
                is_admin: bootstrap.is_admin,
                archive_enabled: bootstrap.archive_enabled,
                service_stats: ws_hook.service_stats.clone(),
                service_cpu_history: ws_hook.service_cpu_history.clone(),
                toggle_launch_dialog,
                open_group_manager,
                go_to_admin,
                go_to_history,
                go_to_settings: go_to_settings.clone(),
                do_logout,
                toggle_header_collapsed,
            }) }

            // Launch session dialog
            if ui_state.show_launch_dialog {
                <LaunchDialog
                    on_close={on_launch_close}
                    on_launched={on_launch_success}
                    launcher_refresh={ws_hook.launcher_event_counter}
                />
            }

            if groups_on && groups_ctrl.group_dialog.is_some() {
                if let Some(group) = groups_ctrl.editing_group.clone() {
                    <GroupEditor
                        group={group}
                        groups={groups_ctrl.groups.clone()}
                        sessions={active_sessions.clone()}
                        launcher_refresh={ws_hook.launcher_event_counter}
                        on_close={{ let dialog = groups_ctrl.group_dialog.clone(); Callback::from(move |()| dialog.set(Some(GroupDialog::Manage))) }}
                        on_saved={groups_ctrl.on_group_saved.clone()}
                    />
                } else {
                    <GroupManager
                        groups={groups_ctrl.groups.clone()}
                        on_close={{ let dialog = groups_ctrl.group_dialog.clone(); Callback::from(move |()| dialog.set(None)) }}
                        on_choose={{ let dialog = groups_ctrl.group_dialog.clone(); Callback::from(move |choice| dialog.set(Some(choice))) }}
                    />
                }
            }

            if loading {
                <div class="loading">
                    <div class="spinner"></div>
                    <p>{ "Loading sessions..." }</p>
                </div>
            } else if active_sessions.is_empty() && (!groups_on || groups_ctrl.groups.is_empty()) {
                <div class="onboarding-container">
                    <OnboardingTutorial on_open_launch={on_new_session} />
                </div>
            } else {
                <>
                    <div
                        class={classes!(
                            "dashboard-body",
                            ui_state.rail_position.body_class(),
                            if is_mobile_dashboard { Some("mobile-session-mode") } else { None },
                        )}
                        style={prefs.body_style()}
                    >
                        if !is_mobile_dashboard {
                            <SessionRail
                                approval_members={approval_members}
                                down_members={down_members.clone()}
                                on_renamed={sessions_hook.refresh.clone()}
                                sessions={active_sessions.clone()}
                                focused_index={focus.focused_index}
                                awaiting_sessions={effective_awaiting.clone()}
                                working_sessions={working_sessions.clone()}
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
                                server_version={bootstrap.server_version.clone()}
                                on_select={groups_ctrl.on_select_rail_session.clone()}
                                groups={groups_ctrl.groups.clone()}
                                open_group={groups_ctrl.open_group.as_ref().map(|g| g.id)}
                                on_open_group={groups_ctrl.on_open_group.clone()}
                                on_leave={actions.on_leave.clone()}
                                on_delete={session_close.on_delete.clone()}
                                archive_enabled={bootstrap.archive_enabled}
                                on_toggle_hidden={actions.on_toggle_hidden.clone()}
                                on_toggle_inactive_hidden={actions.on_toggle_inactive_hidden.clone()}
                                on_stop={actions.on_stop.clone()}
                                on_toggle_pause={actions.on_toggle_pause.clone()}
                            />
                        }

                        <div class={classes!(
                            "session-views-container",
                            if keyboard_nav.nav_mode { Some("nav-mode") } else { None },
                            if is_mobile_dashboard && !groups_ctrl.group_view && session_state.focused_id.is_none() {
                                Some("mobile-empty")
                            } else {
                                None
                            },
                            groups_ctrl.group_view.then_some("group-mode"),
                            (groups_ctrl.group_view && groups_ctrl.group_lead.is_none()).then_some("group-leadless"),
                        )}>
                            if active_sessions.is_empty() && !groups_ctrl.group_view {
                                <div class="onboarding-container">
                                    <OnboardingTutorial on_open_launch={on_new_session} />
                                </div>
                            }
                            {
                                match &groups_ctrl.open_group {
                                    Some(group) => html! {
                                        <WorkerCards
                                            group={group.clone()}
                                            sessions={active_sessions.clone()}
                                            attention={attention.rows.clone()}
                                            on_open={groups_ctrl.on_open_worker.clone()}
                                            on_close={groups_ctrl.on_open_group.reform(|()| None)}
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
                                        let visibility = if groups_ctrl.group_view {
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
                                                    on_connected_change={actions.on_connected_change.clone()}
                                                    on_branch_change={actions.on_branch_change.clone()}
                                                    on_activity={actions.on_activity.clone()}
                                                    on_agent_message={actions.on_agent_message.clone()}
                                                    current_user_id={session.portal.account_id().map(|id| id.to_string())}
                                                    interrupt_signal={focus.interrupt_signal}
                                                    jump_to_latest_signal={focus.jump_to_latest_signal}
                                                    stt_enabled={bootstrap.stt_enabled}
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
                        <super::mobile_ready::MobileReady
                            down_members={down_members}
                            working_sessions={working_sessions}
                            sessions={active_sessions.clone()}
                            rows={attention.rows.clone()}
                            groups={groups_ctrl.groups.clone()}
                            open_group={groups_ctrl.open_group.as_ref().map(|g| g.id)}
                            on_open_group={groups_ctrl.on_open_group.clone()}
                            hidden={effective_hidden_sessions.clone()}
                            focused={session_state.focused_id}
                            unavailable={attention.unavailable}
                            mutation_failed={attention.mutation_failed}
                            toast={attention.toast}
                            on_dismiss={attention.dismiss.clone()}
                            on_select={on_mobile_select}
                            on_mute={attention.mute.clone()}
                            on_mark_read={attention.mark_read.clone()}
                            on_settings={go_to_settings}
                            connected={session_state.connected_sessions.clone()}
                            archive_enabled={bootstrap.archive_enabled}
                            on_stop={actions.on_stop.clone()}
                            on_toggle_hidden={actions.on_toggle_hidden.clone()}
                            on_toggle_pause={actions.on_toggle_pause.clone()}
                            on_leave={actions.on_leave.clone()}
                            on_delete={session_close.on_delete.clone()}
                            on_renamed={sessions_hook.refresh.clone()}
                        />
                    }

                    { render_keyboard_hints(
                        keyboard_nav.nav_mode,
                        nav_mode_shortcut,
                        &bootstrap.server_version,
                        &bootstrap.git_hash,
                        &bootstrap.build_time,
                    ) }
                </>
            }

            { render_route_and_modal_overlays(DashboardOverlaysView {
                route,
                settings_open,
                show_help: ui_state.show_help,
                pending_leave: ui_state.pending_leave,
                sessions: &sessions,
                current_user_id: bootstrap.current_user_id,
                close_panel,
                open_history_session,
                close_history_session,
                on_history_restored,
                close_help,
                on_confirm_leave: actions.on_confirm_leave,
                on_cancel_leave: actions.on_cancel_leave,
            }) }
        </div>
    }
}
