mod account_panel;
mod agent_install;
pub(crate) mod agent_login;
mod agents_panel;
mod appearance_panel;
mod health_timer_panel;
mod launchers_panel;
mod linked_portals;
mod notifications_panel;
mod pebble;
mod performance_panel;
mod plugins_panel;
mod profile_panel;
mod schedule_panel;
mod session_forward;
mod sessions_panel;
mod shared_hosts;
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
    Pebble,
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

// Both navigation layouts and routed deep links use the same destinations.
type Destination = (SettingsTab, &'static str, &'static str);
const SECTIONS: &[(&str, &[Destination])] = &[
    (
        "Personal",
        &[
            (SettingsTab::Account, "account", "Account"),
            (SettingsTab::Appearance, "appearance", "Appearance"),
            (SettingsTab::Notifications, "notifications", "Notifications"),
        ],
    ),
    (
        "Workspace",
        &[
            (SettingsTab::Sessions, "sessions", "Sessions"),
            (SettingsTab::Schedule, "schedule", "Schedule"),
            (SettingsTab::Performance, "performance", "Performance"),
        ],
    ),
    (
        "Connections",
        &[
            (SettingsTab::Computers, "computers", "Computers"),
            (SettingsTab::Plugins, "plugins", "Plugins"),
            (SettingsTab::Pebble, "pebble", "Pebble Index"),
            (
                SettingsTab::LinkedPortals,
                "linked-portals",
                "Linked portals",
            ),
        ],
    ),
    (
        "Access",
        &[
            (SettingsTab::Tokens, "credentials", "Proxy credentials"),
            (SettingsTab::Secrets, "secrets", "Secrets"),
        ],
    ),
];

fn destination(slug: &str) -> Destination {
    SECTIONS
        .iter()
        .flat_map(|(_, entries)| entries.iter())
        .find(|(_, key, _)| *key == slug)
        .copied()
        .unwrap_or(SECTIONS[0].1[0])
}

#[derive(Properties, PartialEq)]
pub struct SettingsPageProps {
    #[prop_or_default]
    pub secret_job_id: Option<String>,
    /// Only the standalone route participates in browser navigation.
    #[prop_or_default]
    pub route_tab: Option<String>,
    #[prop_or_default]
    pub on_route_tab: Option<Callback<String>>,
    pub on_close: Callback<()>,
}

#[function_component(SettingsPage)]
pub fn settings_page(props: &SettingsPageProps) -> Html {
    let overlay_tab = use_state(|| "account".to_owned());
    let (active_tab, active_slug, _) =
        destination(props.route_tab.as_deref().unwrap_or(&overlay_tab));
    // Counts for tab badges (updated when panels load their data)
    let session_count = use_state(|| None::<usize>);
    let expiring_token_count = use_state(|| 0usize);

    let on_sessions_loaded = {
        let session_count = session_count.clone();
        Callback::from(move |sessions: Vec<SessionInfo>| {
            session_count.set(Some(sessions.len()));
        })
    };

    let on_tokens_loaded = {
        let expiring_token_count = expiring_token_count.clone();
        Callback::from(move |tokens: Vec<ProxyTokenInfo>| {
            expiring_token_count.set(count_expiring_tokens(&tokens));
        })
    };

    let select = {
        let route = props.on_route_tab.clone();
        Callback::from(move |slug: String| {
            if slug != active_slug {
                if let Some(route) = &route {
                    route.emit(slug);
                } else {
                    overlay_tab.set(slug);
                }
            }
        })
    };
    let on_mobile_select = {
        let select = select.clone();
        Callback::from(move |event: Event| {
            select.emit(
                event
                    .target_unchecked_into::<web_sys::HtmlSelectElement>()
                    .value(),
            );
        })
    };
    let badge = |tab| match tab {
        SettingsTab::Sessions => (*session_count).map(|n| ("count-badge", n)),
        SettingsTab::Tokens if *expiring_token_count > 0 => {
            Some(("expiring-badge", *expiring_token_count))
        }
        _ => None,
    };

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

            <div class="settings-layout">
            <nav class="settings-nav" aria-label="Settings">
                <div class="settings-sidebar">
                    { for SECTIONS.iter().map(|(section, tabs)| html! {
                        <section aria-label={*section}>
                            <h2>{ *section }</h2>
                            { for tabs.iter().copied().map(|(tab, slug, label)| {
                                let current = (tab == active_tab).then_some("page");
                                let text = html! { <>
                                    { label }
                                    if let Some((class, count)) = badge(tab) { <span {class}>{ count }</span> }
                                </> };
                                if props.on_route_tab.is_some() {
                                    let select = select.clone();
                                    let onclick = Callback::from(move |e: MouseEvent| {
                                        if !e.ctrl_key() && !e.meta_key() && !e.shift_key() && !e.alt_key() {
                                            e.prevent_default();
                                            select.emit(slug.to_owned());
                                        }
                                    });
                                    html! { <a href={format!("?tab={slug}")} {onclick} aria-current={current}>{text}</a> }
                                } else {
                                    let onclick = select.reform(move |_| slug.to_owned());
                                    html! { <button type="button" {onclick} aria-current={current}>{text}</button> }
                                }
                            }) }
                        </section>
                    }) }
                </div>
                <select class="settings-picker" aria-label="Settings section" onchange={on_mobile_select}>
                    { for SECTIONS.iter().map(|(section, tabs)| html! {
                        <optgroup label={*section}>
                            { for tabs.iter().copied().map(|(tab, slug, label)| html! {
                                <option value={slug} selected={tab == active_tab}>
                                    { badge(tab).map_or_else(|| label.to_owned(), |(_, count)| format!("{label} ({count})")) }
                                </option>
                            }) }
                        </optgroup>
                    }) }
                </select>
            </nav>
            <main class="settings-content">
                if active_tab == SettingsTab::Pebble { <pebble::PebblePanel /> }
                if active_tab == SettingsTab::LinkedPortals { <linked_portals::LinkedPortals /> }
                if active_tab == SettingsTab::Account {
                    <AccountPanel />
                }
                if active_tab == SettingsTab::Computers {
                    <LaunchersPanel />
                    <shared_hosts::SharedHostsPanel />
                }
                if active_tab == SettingsTab::Plugins {
                    <PluginsPanel />
                }
                if active_tab == SettingsTab::Tokens {
                    <TokensPanel on_tokens_loaded={on_tokens_loaded} />
                }
                if active_tab == SettingsTab::Secrets {
                    <crate::pages::secrets::SecretsPage embedded={true} job_id={props.secret_job_id.clone()} />
                }
                if active_tab == SettingsTab::Notifications {
                    <NotificationsPanel />
                }
                if active_tab == SettingsTab::Schedule {
                    <SchedulePanel />
                }
                if active_tab == SettingsTab::Sessions {
                    <SessionsPanel on_sessions_loaded={on_sessions_loaded} />
                }
                if active_tab == SettingsTab::Performance {
                    <PerformancePanel />
                }
                if active_tab == SettingsTab::Appearance {
                    <AppearancePanel />
                }
            </main>
            </div>
        </div>
    }
}
