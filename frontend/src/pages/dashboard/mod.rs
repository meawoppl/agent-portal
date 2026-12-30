//! Dashboard page components
//!
//! This module contains the main dashboard page and its sub-components:
//! - `DashboardPage`: Main orchestrating component
//! - `SessionRail`: Horizontal carousel of session pills
//! - `SessionView`: Terminal view for a single session
//! - `PermissionDialog`: Permission prompt and AskUserQuestion dialogs

mod attention;
mod chrome;
mod mobile_ready;
mod page;
mod page_bootstrap;
mod page_focus;
mod page_state;
mod permission_dialog;
mod prefs;
mod session_actions;
mod session_close;
mod session_order;
pub(crate) mod session_rail;
mod session_view;
mod types;
mod working_groups;
mod working_groups_controller;

pub use page::DashboardPage;
pub use types::{
    load_group_by_host, load_nav_mode_shortcut, load_pill_width, load_rail_position,
    load_reading_width, load_side_rail_width, load_vim_mode, load_waiting_outline,
    load_working_groups_enabled, load_working_pulse, save_group_by_host, save_nav_mode_shortcut,
    save_pill_width, save_rail_position, save_reading_width, save_side_rail_width, save_vim_mode,
    save_waiting_outline, save_working_groups_enabled, save_working_pulse, working_pulse_style,
    NavModeShortcut, PortalSession, RailPosition, COMPACT_PILL_WIDTH, FULL_READING_WIDTH,
    MAX_SIDE_RAIL_WIDTH, MIN_READING_WIDTH, MIN_SIDE_RAIL_WIDTH, ORIGINAL_PILL_WIDTH,
};
