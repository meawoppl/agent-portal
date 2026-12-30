//! Session mutation callbacks and memoized `SessionView` event bridges for the dashboard.

use super::page_state::{
    DashboardSessionAction, DashboardSessionState, DashboardUiAction, DashboardUiState,
};
use super::session_rail::{ActivityRef, AgentMessageBroadcast, BroadcastRef};
use super::session_view::ActivityTag;
use super::types::{save_hidden_sessions, save_inactive_hidden, PortalSession};
use crate::portal_client::{PortalClient, SessionKey};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::MouseEvent;
use yew::prelude::*;

/// The session behind `key`, for page-level actions that must reach the
/// portal it lives on.
pub(super) fn find_session(sessions: &[PortalSession], key: SessionKey) -> Option<&PortalSession> {
    sessions.iter().find(|s| s.key == key)
}

/// The home portal plus each other portal the dashboard holds sessions on,
/// once each.
pub(super) fn distinct_portals(
    home: PortalClient,
    sessions: &[PortalSession],
) -> Vec<PortalClient> {
    let mut portals = vec![home];
    for session in sessions {
        if !portals.iter().any(|p| p.conn() == session.portal.conn()) {
            portals.push(session.portal.clone());
        }
    }
    portals
}

pub(super) type BranchChangeEvent = (
    SessionKey,
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<shared::PrRef>,
);

pub(super) struct SessionActionsConfig {
    pub sessions: Vec<PortalSession>,
    pub home_user: Option<Uuid>,
    pub refresh: Callback<()>,
    pub set_sessions: Callback<Vec<PortalSession>>,
    pub ui_state: UseReducerHandle<DashboardUiState>,
    pub session_state: UseReducerHandle<DashboardSessionState>,
    pub activity_timestamps: ActivityRef,
    pub agent_message_broadcasts: BroadcastRef,
}

pub(super) struct DashboardSessionActions {
    pub on_leave: Callback<SessionKey>,
    pub on_cancel_leave: Callback<MouseEvent>,
    pub on_confirm_leave: Callback<MouseEvent>,
    pub on_toggle_hidden: Callback<SessionKey>,
    pub on_stop: Callback<SessionKey>,
    pub on_toggle_pause: Callback<(SessionKey, bool)>,
    pub on_toggle_inactive_hidden: Callback<MouseEvent>,
    pub on_connected_change: Callback<(SessionKey, bool)>,
    pub on_activity: Callback<(SessionKey, ActivityTag, f64)>,
    pub on_agent_message: Callback<(SessionKey, SessionKey, f64)>,
    pub on_branch_change: Callback<BranchChangeEvent>,
}

#[hook]
pub(super) fn use_dashboard_session_actions(
    config: SessionActionsConfig,
) -> DashboardSessionActions {
    let SessionActionsConfig {
        sessions,
        home_user,
        refresh,
        set_sessions,
        ui_state,
        session_state,
        activity_timestamps,
        agent_message_broadcasts,
    } = config;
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
        let refresh = refresh.clone();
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
        Callback::from(move |_: MouseEvent| {
            let new_val = !ui_state.inactive_hidden;
            save_inactive_hidden(new_val);
            ui_state.dispatch(DashboardUiAction::SetInactiveHidden(new_val));
        })
    };

    let on_activity = use_callback(
        activity_timestamps,
        move |(session_id, tag, timestamp): (SessionKey, ActivityTag, f64), activity_timestamps| {
            activity_timestamps.push(session_id, tag, timestamp);
        },
    );

    let on_agent_message = use_callback(
        agent_message_broadcasts,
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
        (set_sessions, sessions),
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

    DashboardSessionActions {
        on_leave,
        on_cancel_leave,
        on_confirm_leave,
        on_toggle_hidden,
        on_stop,
        on_toggle_pause,
        on_toggle_inactive_hidden,
        on_connected_change,
        on_activity,
        on_agent_message,
        on_branch_change,
    }
}
