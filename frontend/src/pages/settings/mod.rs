mod account_panel;
mod agent_install;
pub(crate) mod agent_login;
mod agents_panel;
mod appearance_panel;
mod health_timer_panel;
mod launchers_panel;
mod linked_portals;
mod notifications_panel;
mod performance_panel;
mod plugins_panel;
mod profile_panel;
mod schedule_panel;
mod session_forward;
mod sessions_panel;
mod tokens_panel;

use crate::utils;
use account_panel::AccountPanel;
use appearance_panel::AppearancePanel;
use launchers_panel::LaunchersPanel;
use notifications_panel::NotificationsPanel;
use performance_panel::PerformancePanel;
use plugins_panel::PluginsPanel;
use schedule_panel::SchedulePanel;
use sessions_panel::SessionsPanel;
use shared::{ProxyTokenInfo, SessionInfo};
use tokens_panel::{count_expiring_tokens, TokensPanel};
use yew::prelude::*;

#[derive(Clone, Copy, PartialEq)]
enum SettingsTab {
    Account,
    LinkedPortals,
    Computers,
    Plugins,
    Sessions,
    Tokens,
    Secrets,
    Notifications,
    Schedule,
    Performance,
    Appearance,
}

/// `/settings?tab=plugins` and `?tab=secrets` open their matching panels, so other surfaces can link
/// straight to it.
fn initial_tab() -> SettingsTab {
    let search = web_sys::window()
        .and_then(|w| w.location().search().ok())
        .unwrap_or_default();
    if search
        .trim_start_matches('?')
        .split('&')
        .any(|p| p == "tab=secrets")
    {
        SettingsTab::Secrets
    } else if search
        .trim_start_matches('?')
        .split('&')
        .any(|p| p == "tab=plugins")
    {
        SettingsTab::Plugins
    } else {
        SettingsTab::Account
    }
}

#[derive(Properties, PartialEq)]
pub struct SettingsPageProps {
    #[prop_or_default]
    pub secret_job_id: Option<String>,
    #[prop_or_default]
    pub secret_delete_reference: Option<String>,
    pub on_close: Callback<()>,
}

#[function_component(SettingsPage)]
pub fn settings_page(props: &SettingsPageProps) -> Html {
    let active_tab = use_state(initial_tab);

    // Counts for tab badges (updated when panels load their data)
    let session_count = use_state(|| 0usize);
    let expiring_token_count = use_state(|| 0usize);

    let on_sessions_loaded = {
        let session_count = session_count.clone();
        Callback::from(move |sessions: Vec<SessionInfo>| {
            session_count.set(sessions.len());
        })
    };

    let on_tokens_loaded = {
        let expiring_token_count = expiring_token_count.clone();
        Callback::from(move |tokens: Vec<ProxyTokenInfo>| {
            expiring_token_count.set(count_expiring_tokens(&tokens));
        })
    };

    // Tab click handlers — one-line closure factory, see `make_sort_handler`
    // in `admin/users_tab.rs` for the pattern.
    let make_tab_handler = |tab: SettingsTab| {
        let active_tab = active_tab.clone();
        Callback::from(move |_: MouseEvent| active_tab.set(tab))
    };
    let on_account_tab = make_tab_handler(SettingsTab::Account);
    let on_linked_tab = make_tab_handler(SettingsTab::LinkedPortals);
    let on_computers_tab = make_tab_handler(SettingsTab::Computers);
    let on_plugins_tab = make_tab_handler(SettingsTab::Plugins);
    let on_sessions_tab = make_tab_handler(SettingsTab::Sessions);
    let on_tokens_tab = make_tab_handler(SettingsTab::Tokens);
    let on_secrets_tab = make_tab_handler(SettingsTab::Secrets);
    let on_notifications_tab = make_tab_handler(SettingsTab::Notifications);
    let on_schedule_tab = make_tab_handler(SettingsTab::Schedule);
    let on_performance_tab = make_tab_handler(SettingsTab::Performance);
    let on_appearance_tab = make_tab_handler(SettingsTab::Appearance);

    let go_back = {
        let on_close = props.on_close.clone();
        Callback::from(move |_| on_close.emit(()))
    };

    html! {
        <div class="settings-container">
            <header class="settings-header">
                <button class="header-button" onclick={go_back}>
                    { "< Back" }
                </button>
                <h1>{ "Settings" }</h1>
                <button class="header-button logout" onclick={Callback::from(|_| utils::logout())}>
                    { "Logout" }
                </button>
            </header>

            <nav class="settings-tabs">
                <button class={classes!("tab-button", (*active_tab == SettingsTab::LinkedPortals).then_some("active"))} onclick={on_linked_tab}>{"Linked portals"}</button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Account).then_some("active"))}
                    onclick={on_account_tab}
                >
                    { "Account" }
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Computers).then_some("active"))}
                    onclick={on_computers_tab}
                >
                    { "Computers" }
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Plugins).then_some("active"))}
                    onclick={on_plugins_tab}
                >
                    { "Plugins" }
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Sessions).then_some("active"))}
                    onclick={on_sessions_tab}
                >
                    { "Sessions" }
                    <span class="count-badge">{ *session_count }</span>
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Tokens).then_some("active"))}
                    onclick={on_tokens_tab}
                >
                    { "Credentials" }
                    if *expiring_token_count > 0 {
                        <span class="expiring-badge">{ *expiring_token_count }</span>
                    }
                </button>
                <button class={classes!("tab-button", (*active_tab == SettingsTab::Secrets).then_some("active"))} onclick={on_secrets_tab}>{"Secrets"}</button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Notifications).then_some("active"))}
                    onclick={on_notifications_tab}
                >
                    { "Notifications" }
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Schedule).then_some("active"))}
                    onclick={on_schedule_tab}
                >
                    { "Schedule" }
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Performance).then_some("active"))}
                    onclick={on_performance_tab}
                >
                    { "Performance" }
                </button>
                <button
                    class={classes!("tab-button", (*active_tab == SettingsTab::Appearance).then_some("active"))}
                    onclick={on_appearance_tab}
                >
                    { "Appearance" }
                </button>
            </nav>

            <main class="settings-content">
                if *active_tab == SettingsTab::LinkedPortals { <linked_portals::LinkedPortals /> }
                if *active_tab == SettingsTab::Account {
                    <AccountPanel />
                }
                if *active_tab == SettingsTab::Computers {
                    <LaunchersPanel />
                }
                if *active_tab == SettingsTab::Plugins {
                    <PluginsPanel />
                }
                if *active_tab == SettingsTab::Tokens {
                    <TokensPanel on_tokens_loaded={on_tokens_loaded} />
                }
                if *active_tab == SettingsTab::Secrets {
                    <crate::pages::secrets::SecretsPage embedded={true} job_id={props.secret_job_id.clone()} delete_reference={props.secret_delete_reference.clone()} />
                }
                if *active_tab == SettingsTab::Notifications {
                    <NotificationsPanel />
                }
                if *active_tab == SettingsTab::Schedule {
                    <SchedulePanel />
                }
                if *active_tab == SettingsTab::Sessions {
                    <SessionsPanel on_sessions_loaded={on_sessions_loaded} />
                }
                if *active_tab == SettingsTab::Performance {
                    <PerformancePanel />
                }
                if *active_tab == SettingsTab::Appearance {
                    <AppearancePanel />
                }
            </main>
        </div>
    }
}
