//! Dashboard chrome: status banners, top header, keyboard hints footer, and modal overlays.

use super::session_actions::find_session;
use super::types::{NavModeShortcut, PortalSession};
use crate::components::{ConfirmModal, ConfirmModalStyle, HelpOverlay, ServiceMonitor};
use crate::federation::Federation;
use crate::pages::admin::AdminPage;
use crate::pages::history::{HistoryBrowserPage, HistoryTranscriptPage};
use crate::portal_client::SessionKey;
use crate::{Route, SettingsRoute};
use shared::ServiceStats;
use std::collections::HashMap;
use uuid::Uuid;
use web_sys::MouseEvent;
use yew::prelude::*;

pub(super) struct DashboardHeaderView<'a> {
    pub app_title: &'a str,
    pub header_collapsed: bool,
    pub is_mobile_dashboard: bool,
    pub show_launch_dialog: bool,
    pub groups_on: bool,
    pub is_admin: bool,
    pub archive_enabled: bool,
    pub service_stats: Vec<ServiceStats>,
    pub service_cpu_history: HashMap<String, Vec<f64>>,
    pub toggle_launch_dialog: Callback<MouseEvent>,
    pub open_group_manager: Callback<MouseEvent>,
    pub go_to_admin: Callback<MouseEvent>,
    pub go_to_history: Callback<MouseEvent>,
    pub go_to_settings: Callback<MouseEvent>,
    pub do_logout: Callback<MouseEvent>,
    pub toggle_header_collapsed: Callback<MouseEvent>,
}

pub(super) struct DashboardOverlaysView<'a> {
    pub route: Option<Route>,
    pub settings_open: bool,
    pub show_help: bool,
    pub pending_leave: Option<SessionKey>,
    pub sessions: &'a [PortalSession],
    pub current_user_id: Option<Uuid>,
    pub close_panel: Callback<()>,
    pub open_history_session: Callback<(String, String)>,
    pub close_history_session: Callback<()>,
    pub on_history_restored: Callback<Uuid>,
    pub close_help: Callback<()>,
    pub on_confirm_leave: Callback<MouseEvent>,
    pub on_cancel_leave: Callback<MouseEvent>,
}

pub(super) fn render_status_banners(
    federation: Option<&Federation>,
    update_available: Option<&str>,
    server_shutdown_reason: Option<&str>,
    home_unreachable: bool,
    session_close_banner: Html,
) -> Html {
    html! {
        <>
            if let Some(registry) = federation {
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
                if let Some(version) = update_available {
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
                if let Some(reason) = server_shutdown_reason {
                    html! {
                        <div class="server-shutdown-banner" role="status">
                            <span class="shutdown-banner-dot" aria-hidden="true"></span>
                            <span class="shutdown-banner-text">
                                { format!("Server restarting ({reason}) — reconnecting…") }
                            </span>
                        </div>
                    }
                } else if home_unreachable {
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

            { session_close_banner }
        </>
    }
}

pub(super) fn render_dashboard_header(view: DashboardHeaderView<'_>) -> Html {
    html! {
        // Header. The collapse toggle shrinks it to a slim full-width
        // pull strip (title and actions hidden) for vertical space —
        // most valuable on phones, available everywhere.
        <header class={classes!(
            "focus-flow-header",
            view.header_collapsed.then_some("collapsed"),
        )}>
            <h1>{ view.app_title }</h1>
            <div class="header-actions">
                {
                    // Machine stats are a desktop affordance; phones get the header space back.
                    if view.is_mobile_dashboard {
                        html! {}
                    } else {
                        html! {
                            <ServiceMonitor
                                services={view.service_stats}
                                cpu_history={view.service_cpu_history}
                            />
                        }
                    }
                }
                <button
                    class={classes!("new-session-button", if view.show_launch_dialog { "active" } else { "" })}
                    onclick={view.toggle_launch_dialog}
                    title={if view.show_launch_dialog { "Close" } else { "Launch a session or install agent-portal" }}
                >
                    {
                        if view.show_launch_dialog {
                            "Close"
                        } else if view.is_mobile_dashboard {
                            "+ New"
                        } else {
                            "+ Launch Session"
                        }
                    }
                </button>
                if view.groups_on && !view.is_mobile_dashboard {
                    <button
                        type="button"
                        class="header-button"
                        aria-haspopup="dialog"
                        onclick={view.open_group_manager}
                    >
                        { "Edit groups" }
                    </button>
                }
                {
                    if view.is_admin {
                        html! {
                            <button class="header-button" onclick={view.go_to_admin}>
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
                    if view.archive_enabled {
                        html! {
                            <button class="header-button" onclick={view.go_to_history}>
                                { "History" }
                            </button>
                        }
                    } else {
                        html! {}
                    }
                }
                <button class="header-button" onclick={view.go_to_settings}>
                    { "Settings" }
                </button>
                <button class="header-button logout" onclick={view.do_logout}>
                    { "Logout" }
                </button>
            </div>
            <button
                class="header-collapse-toggle"
                onclick={view.toggle_header_collapsed}
                title={if view.header_collapsed { "Expand header" } else { "Collapse header" }}
                aria-label={if view.header_collapsed { "Expand header" } else { "Collapse header" }}
            >
                { if view.header_collapsed { "▾" } else { "▴" } }
            </button>
        </header>
    }
}

pub(super) fn render_keyboard_hints(
    nav_mode: bool,
    nav_mode_shortcut: NavModeShortcut,
    server_version: &str,
    git_hash: &str,
    build_time: &str,
) -> Html {
    html! {
        <div class={classes!("keyboard-hints", if nav_mode { Some("nav-mode") } else { None })}>
            <div class="hints-content">
                {
                    if nav_mode {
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
                            >{ git_hash }</a>
                        }
                        if !build_time.is_empty() && build_time != "unknown" {
                            <span class="build-time">{ format!(" · {build_time}") }</span>
                        }
                    </span>
                }
            </div>
        </div>
    }
}

pub(super) fn render_route_and_modal_overlays(view: DashboardOverlaysView<'_>) -> Html {
    html! {
        <>
            // Admin modal — full-page overlay preserves dashboard state
            if view.route == Some(Route::Admin) {
                <div class="full-page-modal">
                    <AdminPage on_close={view.close_panel.clone()} current_user_id={view.current_user_id} />
                </div>
            }

            // Settings modal — full-page overlay preserves dashboard state
            if view.settings_open {
                <div class="full-page-modal">
                    <SettingsRoute />
                </div>
            }

            // History overlay — same full-page treatment as Settings, and it
            // hosts the transcript view too so opening one never leaves the
            // dashboard.
            if matches!(view.route, Some(Route::History | Route::HistorySession { .. })) {
                <div class="full-page-modal">
                    if let Some(Route::HistorySession { user, session }) = view.route {
                        // Keyed per transcript; see the `HistorySession` route.
                        <HistoryTranscriptPage
                            key={format!("{user}/{session}")}
                            user={user.clone()}
                            session={session.clone()}
                            on_back={view.close_history_session}
                            current_user_id={view.current_user_id}
                            on_restored={view.on_history_restored}
                        />
                    } else {
                        <HistoryBrowserPage
                            on_close={view.close_panel}
                            on_open_session={view.open_history_session}
                        />
                    }
                </div>
            }

            // Keyboard shortcuts help overlay (press `?`)
            if view.show_help {
                <HelpOverlay on_close={view.close_help} />
            }

            // Leave confirmation modal
            {
                if let Some(session_id) = view.pending_leave {
                    let session_name = find_session(view.sessions, session_id)
                        .map(|s| s.info.session_name.as_str())
                        .unwrap_or("this session");

                    html! {
                        <ConfirmModal
                            title="Leave Session?"
                            message={format!("Are you sure you want to leave \"{}\"?", session_name)}
                            warning="You will need to be re-invited to access this session again."
                            confirm_label="Leave"
                            style={ConfirmModalStyle::Danger}
                            on_confirm={view.on_confirm_leave}
                            on_cancel={view.on_cancel_leave}
                        />
                    }
                } else {
                    html! {}
                }
            }
        </>
    }
}
