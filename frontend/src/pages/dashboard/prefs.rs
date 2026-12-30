//! Dashboard appearance preferences and responsive viewport tracking.

use super::page_state::{DashboardUiAction, DashboardUiState};
use super::types::{
    load_group_by_host, load_pill_width, load_rail_position, load_reading_width,
    load_side_rail_width, load_waiting_outline, load_working_groups_enabled, load_working_pulse,
    reading_width_css,
};
use gloo::events::EventListener;
use yew::prelude::*;

/// Persisted appearance and layout preferences loaded from `localStorage` and
/// re-synced whenever the Settings overlay closes.
pub(super) struct DashboardPrefs {
    pub waiting_outline: bool,
    pub working_pulse: u8,
    pub pill_width: u16,
    pub side_rail_width: u16,
    pub reading_width: u16,
    pub working_groups_enabled: bool,
}

impl DashboardPrefs {
    pub fn body_style(&self) -> String {
        format!(
            "--session-pill-min-width: {}px; --side-rail-width: {}px; --reading-width: {}",
            self.pill_width,
            self.side_rail_width,
            reading_width_css(self.reading_width),
        )
    }
}

#[hook]
pub(super) fn use_dashboard_prefs(
    settings_open: bool,
    ui_state: UseReducerHandle<DashboardUiState>,
) -> DashboardPrefs {
    let waiting_outline = use_state(load_waiting_outline);
    let working_pulse = use_state(load_working_pulse);
    let pill_width = use_state(load_pill_width);
    let side_rail_width = use_state(load_side_rail_width);
    let reading_width = use_state(load_reading_width);
    let working_groups_enabled = use_state(load_working_groups_enabled);

    let was_settings_open = use_mut_ref(|| false);
    {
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
                waiting_outline.set(load_waiting_outline());
                working_pulse.set(load_working_pulse());
                pill_width.set(load_pill_width());
                side_rail_width.set(load_side_rail_width());
                reading_width.set(load_reading_width());
                working_groups_enabled.set(load_working_groups_enabled());
            }
        });
    }

    DashboardPrefs {
        waiting_outline: *waiting_outline,
        working_pulse: *working_pulse,
        pill_width: *pill_width,
        side_rail_width: *side_rail_width,
        reading_width: *reading_width,
        working_groups_enabled: *working_groups_enabled,
    }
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
pub(super) fn use_mobile_dashboard() -> bool {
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
