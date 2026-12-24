mod browser_protocol;
mod claude_adapter;
mod components;
mod dashboard_rpc;
mod federation;
mod health_timer;
mod hooks;
mod linked_credentials;
mod linked_media;
mod notification_launch;
mod notification_sound;
mod pages;
mod portal_client;
mod session_mux;
mod shared_hosts_api;
#[cfg(test)]
pub mod test_fixtures;
pub mod utils;

/// Application version — derived at build time from the git commit count
/// (see `build-support/identity.rs`, issue #1096).
pub const VERSION: &str = BUILD_INFO.version;

use health_timer::HealthTimerReminder;
use pages::{
    access_denied::AccessDeniedPage, admin::AdminPage, banned::BannedPage,
    dashboard::DashboardPage, demo::DemoPage, history::HistoryBrowserPage,
    history::HistoryTranscriptPage, settings::SettingsPage, splash::SplashPage,
};
use yew::prelude::*;
use yew_router::prelude::*;

#[derive(Clone, Routable, PartialEq)]
pub enum Route {
    #[at("/")]
    Home,
    #[at("/dashboard")]
    Dashboard,
    #[at("/aperture")]
    Aperture,
    #[at("/demo")]
    Demo,
    #[at("/settings")]
    Settings,
    #[at("/secrets")]
    Secrets,
    #[at("/secrets/authorize")]
    SecretAuthorize,
    #[at("/secrets/jobs/:id")]
    SecretJob { id: String },
    #[at("/history")]
    History,
    #[at("/history/:user/:session")]
    HistorySession { user: String, session: String },
    #[at("/admin")]
    Admin,
    #[at("/banned")]
    Banned,
    #[at("/access-denied")]
    AccessDenied,
}

/// Installed apps open `/`. FederationProvider resolves the browser's account
/// before mounting routes, so an existing login can go straight to sessions.
#[function_component(HomeRoute)]
fn home_route() -> Html {
    let signed_in = portal_client::use_portal().account_id().is_some();
    let navigator = use_navigator();
    use_effect_with((navigator, signed_in), |(navigator, signed_in)| {
        if *signed_in {
            if let Some(navigator) = navigator {
                // Back must not return to the startup page and redirect again.
                navigator.replace(&Route::Dashboard);
            }
        }
    });
    if signed_in {
        Html::default()
    } else {
        html! { <SplashPage /> }
    }
}

/// Number of SPA history entries between this panel and its mounted dashboard.
#[derive(Clone, Copy, PartialEq)]
struct DashboardDepth(isize);

fn panel_tab<Q: serde::Serialize>(
    nav: &Navigator,
    route: &Route,
    query: &Q,
    depth: Option<DashboardDepth>,
) {
    if let Some(depth) = depth {
        let _ = nav.push_with_query_and_state(route, query, DashboardDepth(depth.0 + 1));
    } else {
        let _ = nav.push_with_query(route, query);
    }
}

#[function_component(PortalRoutes)]
fn portal_routes() -> Html {
    let route = use_route::<Route>();
    let location = use_location();
    if location
        .and_then(|loc| loc.state::<DashboardDepth>())
        .is_some()
    {
        return html! { <DashboardPage /> };
    }
    route.map(switch).unwrap_or_default()
}

/// Wrapper for /admin route — provides back-navigation on_close callback
#[function_component(AdminRoute)]
fn admin_route() -> Html {
    let Some(navigator) = use_navigator() else {
        return html! {};
    };
    let on_close = Callback::from(move |_| navigator.push(&Route::Dashboard));
    html! { <AdminPage on_close={on_close} /> }
}

/// Wrapper for /settings route — provides back-navigation on_close callback
#[function_component(SettingsRoute)]
fn settings_route() -> Html {
    let Some(navigator) = use_navigator() else {
        return html! {};
    };
    let location = use_location();
    let depth = location
        .as_ref()
        .and_then(|loc| loc.state::<DashboardDepth>())
        .map(|d| *d);
    let query = location
        .and_then(|location| {
            location
                .query::<std::collections::HashMap<String, String>>()
                .ok()
        })
        .unwrap_or_default();
    let route_tab = query
        .get("tab")
        .cloned()
        .unwrap_or_else(|| "account".into());
    let job_id = query.get("secret_job").cloned();
    let tab_nav = navigator.clone();
    let on_route_tab = Callback::from(move |tab: String| {
        let mut next = query.clone();
        next.remove("secret_job");
        next.insert("tab".into(), tab);
        panel_tab(&tab_nav, &Route::Settings, &next, depth);
    });
    let on_close = Callback::from(move |_| match depth {
        Some(d) => navigator.go(-d.0),
        None => navigator.push(&Route::Dashboard),
    });
    html! { <SettingsPage {on_close} {route_tab} {on_route_tab} secret_job_id={job_id} /> }
}

#[derive(Properties, PartialEq)]
struct LegacySecretsProps {
    #[prop_or_default]
    job_id: Option<String>,
}

/// Keep old bookmarks and cleanup-job links useful while Settings owns the UI.
#[function_component(LegacySecretsRoute)]
fn legacy_secrets_route(props: &LegacySecretsProps) -> Html {
    let navigator = use_navigator();
    use_effect_with((navigator, props.job_id.clone()), |(navigator, job_id)| {
        if let Some(navigator) = navigator {
            let mut query = vec![("tab", "secrets")];
            if let Some(id) = job_id {
                query.push(("secret_job", id.as_str()));
            }
            let _ = navigator.replace_with_query(&Route::Settings, &query);
        }
    });
    html! {}
}

fn switch(routes: Route) -> Html {
    match routes {
        Route::Home => html! { <HomeRoute /> },
        Route::Dashboard => html! { <DashboardPage /> },
        Route::Demo => html! { <DemoPage /> },
        Route::Aperture => html! { <pages::aperture::AperturePage /> },
        Route::Settings => html! { <SettingsRoute /> },
        Route::Secrets => html! { <LegacySecretsRoute /> },
        Route::SecretAuthorize => html! { <LegacySecretsRoute /> },
        Route::SecretJob { id } => html! { <LegacySecretsRoute job_id={Some(id)} /> },
        Route::History => html! { <HistoryBrowserPage /> },
        // Keyed by the transcript it shows: a route change between sessions
        // remounts the page, so no state or in-flight fetch from the previous
        // transcript can render under the new one.
        Route::HistorySession { user, session } => html! {
            <HistoryTranscriptPage key={format!("{user}/{session}")} user={user.clone()} session={session.clone()} />
        },
        Route::Admin => html! { <AdminRoute /> },
        Route::Banned => html! { <BannedPage /> },
        Route::AccessDenied => html! { <AccessDeniedPage /> },
    }
}

#[function_component(App)]
fn app() -> Html {
    html! {
        <federation::FederationProvider>
            <hooks::ClientWebSocketProvider>
            <BrowserRouter>
                <notification_launch::NotificationLaunch />
                <PortalRoutes />
                <HealthTimerReminder />
            </BrowserRouter>
            </hooks::ClientWebSocketProvider>
        </federation::FederationProvider>
    }
}

#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn run_app() {
    // Release builds log warnings and errors only: info/debug lines are
    // formatted and sent to the console otherwise, on every user's machine.
    let level = if cfg!(debug_assertions) {
        log::Level::Debug
    } else {
        log::Level::Warn
    };
    wasm_logger::init(wasm_logger::Config::new(level));
    yew::Renderer::<App>::new().render();
}

/// Identity of this compiled artifact, independent of reusable libraries.
pub const BUILD_INFO: shared::build_info::BuildInfo = shared::build_info!();
