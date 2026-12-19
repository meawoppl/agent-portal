//! Shared types for the dashboard module

use crate::portal_client::{ConnId, PortalClient, SessionKey};
use crate::utils::{non_empty, storage_get, storage_set};
use claude_codes::tool_inputs::ToolInput;
use serde::Deserialize;
use shared::SessionInfo;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Answers for multiple AskUserQuestion questions
/// Key is question index, value is the selected answer(s)
pub type QuestionAnswers = HashMap<usize, String>;

/// Storage key for hidden sessions in localStorage
pub const HIDDEN_SESSIONS_STORAGE_KEY: &str = "claude-portal-hidden-sessions";

/// Storage key for inactive hidden state in localStorage
pub const INACTIVE_HIDDEN_STORAGE_KEY: &str = "claude-portal-inactive-hidden";

/// Storage key for session rail orientation in localStorage
pub const RAIL_ORIENTATION_STORAGE_KEY: &str = "claude-portal-rail-orientation";

/// Storage key for the last actively focused session in localStorage
pub const LAST_ACTIVE_SESSION_STORAGE_KEY: &str = "claude-portal-last-active-session";

/// Storage key for the opt-in "group session rail by host" preference.
pub const SESSION_RAIL_GROUP_BY_HOST_STORAGE_KEY: &str = "claude-portal-session-rail-group-by-host";

/// Storage key for the opt-in vim editing mode in localStorage
pub const VIM_MODE_STORAGE_KEY: &str = "claude-portal-vim-mode";

/// Whether the dashboard header is collapsed to its slim pull strip.
pub const HEADER_COLLAPSED_STORAGE_KEY: &str = "claude-portal-header-collapsed";
/// Maximum number of messages held in the frontend live buffer.
///
/// A **rendering** budget, not a history budget. Every buffered record is a live
/// DOM subtree, so this is what keeps a long session interactive — and it is the
/// knob that actually governs perceived speed. #1581 raised it to 1000 and the
/// portal became unusably slow; lowering it back to 100 is what fixed that,
/// measured rather than assumed (the prod host pins `MESSAGE_RETENTION_COUNT`
/// via env, so the wire payload was unchanged across that fix — only the DOM
/// cost moved).
///
/// Deliberately decoupled from `MESSAGE_RETENTION_COUNT`, which stays high:
/// discarding a record from the live view is free, deleting it from the database
/// is not. They were the same number once and that conflation is what made the
/// slowness look like it required a history tradeoff. It did not.
///
/// #1581's concern — muse journaling ~60-90 records per turn, so a small cap
/// evicts the user's own earlier messages — is addressed at the source instead:
/// #1587 screens `reminder.*` scaffolding to `Noop` in the classifier, before
/// the buffer, the socket and the database, removing 41-47% of muse records
/// outright. Note the ordering that implies: this cap is only comfortable for
/// muse sessions **once #1587 has landed**. Until then a muse turn still crowds
/// the live view, though nothing is lost server-side.
pub const MAX_MESSAGES_PER_SESSION: usize = 100;

/// Live-buffer ceiling while the user is scrolled back reading history.
///
/// Evicting from the top of the transcript removes content above the
/// viewport, which shifts whatever the reader is looking at wherever the
/// browser has no CSS scroll anchoring (mobile Safari). So while not tailing,
/// the buffer grows past [`MAX_MESSAGES_PER_SESSION`] instead and is trimmed
/// back once the view is pinned to the bottom again, where top eviction is
/// invisible. This bound only keeps a reader parked through a very long turn
/// from growing the DOM without limit.
pub const MAX_MESSAGES_WHILE_SCROLLED_BACK: usize = 4 * MAX_MESSAGES_PER_SESSION;

/// A session as the dashboard holds it: the row from its portal's
/// `/api/sessions`, the portal it lives on, and the key every piece of client
/// state about it is filed under.
#[derive(Clone, Debug, PartialEq)]
pub struct PortalSession {
    pub key: SessionKey,
    pub portal: PortalClient,
    pub info: SessionInfo,
}

impl PortalSession {
    pub fn new(portal: PortalClient, info: SessionInfo) -> Self {
        Self {
            key: portal.session_key(info.id),
            portal,
            info,
        }
    }
}

/// Type alias for WebSocket sender.
///
/// This is the **producer half** of an unbounded mpsc queue that feeds a
/// single owner task holding the real `ws_bridge` sink. Multiple callers
/// can push concurrently without coordination — see
/// `pages::dashboard::session_view::websocket::send_message`. The previous
/// `Rc<RefCell<Option<Sender>>>` shape was racy under concurrent producers
/// (closes #783).
pub type WsSender = futures_channel::mpsc::UnboundedSender<shared::ClientToServer>;

/// Message data from the API
#[derive(Clone, PartialEq, Deserialize)]
pub struct MessageData {
    pub role: String,
    pub content: String,
    /// ISO 8601 timestamp when message was created
    pub created_at: String,
    /// Typed portal sidecar for attribution (incl. the human sender name via
    /// `meta.source`), timestamp, and delivery state. The former top-level
    /// `user_id`/`sender_name` were redundant with this and have been removed.
    #[serde(default)]
    pub meta: Option<shared::PortalMeta>,
}

/// Response from the messages API endpoint — the shared envelope
/// (`messages` + `total`, the latter unused here) over this module's
/// lenient `MessageData` projection.
pub type MessagesResponse = shared::api::MessagesListResponse<MessageData>;

/// Pending permission request
#[derive(Clone, Debug, PartialEq)]
pub struct PendingPermission {
    pub request_id: String,
    pub tool_name: String,
    pub input: serde_json::Value,
    pub permission_suggestions: Vec<shared::PermissionSuggestion>,
}

impl PendingPermission {
    /// The backend's rule, applied to the raw input: decoding the whole
    /// payload here would fail on any field a newer agent added and turn a
    /// managed checkpoint into an ordinary prompt the backend can't accept.
    pub fn requires_fresh_human_decision(&self) -> bool {
        shared::requires_fresh_human_decision(&self.input)
    }

    pub fn can_remember(&self) -> bool {
        !self.permission_suggestions.is_empty() && !self.requires_fresh_human_decision()
    }
}

/// Parsed AskUserQuestion option
#[derive(Clone, Debug, Deserialize)]
pub struct AskUserOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// Parsed AskUserQuestion question
#[derive(Clone, Debug, Deserialize)]
pub struct AskUserQuestion {
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub options: Vec<AskUserOption>,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
}

/// Parsed AskUserQuestion input
#[derive(Clone, Debug, Deserialize)]
pub struct AskUserQuestionInput {
    pub questions: Vec<AskUserQuestion>,
}

/// Try to parse AskUserQuestion input from permission input
pub fn parse_ask_user_question(input: &serde_json::Value) -> Option<AskUserQuestionInput> {
    serde_json::from_value(input.clone()).ok()
}

/// Load a boolean preference from localStorage (default: false)
fn load_bool_pref(key: &str) -> bool {
    storage_get(key).map(|v| v == "true").unwrap_or(false)
}

/// Save a boolean preference to localStorage
fn save_bool_pref(key: &str, value: bool) {
    storage_set(key, if value { "true" } else { "false" });
}

/// Load whether inactive sessions section is hidden from localStorage
pub fn load_inactive_hidden() -> bool {
    load_bool_pref(INACTIVE_HIDDEN_STORAGE_KEY)
}

/// Save inactive hidden state to localStorage
pub fn save_inactive_hidden(hidden: bool) {
    save_bool_pref(INACTIVE_HIDDEN_STORAGE_KEY, hidden);
}

/// Load whether the dashboard header is collapsed to its slim pull strip
/// (default: expanded). Applies on every viewport; the strip itself is the
/// expand affordance, so the header can never be lost.
pub fn load_header_collapsed() -> bool {
    load_bool_pref(HEADER_COLLAPSED_STORAGE_KEY)
}

/// Save the header-collapsed preference to localStorage.
pub fn save_header_collapsed(collapsed: bool) {
    save_bool_pref(HEADER_COLLAPSED_STORAGE_KEY, collapsed);
}

/// Load whether vim editing mode is enabled from localStorage (default: off).
pub fn load_vim_mode() -> bool {
    load_bool_pref(VIM_MODE_STORAGE_KEY)
}

/// Save the vim editing mode preference to localStorage.
pub fn save_vim_mode(enabled: bool) {
    save_bool_pref(VIM_MODE_STORAGE_KEY, enabled);
}

/// Storage key for the chord that toggles Nav mode.
const NAV_MODE_SHORTCUT_STORAGE_KEY: &str = "claude-portal-nav-mode-shortcut";

/// The chord that toggles Nav mode. Ctrl/Cmd+K is the default, but Ctrl+K is
/// also kill-to-end-of-line in macOS text fields and emacs-style key themes,
/// so users who rely on that pick a chord that leaves it alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavModeShortcut {
    CtrlOrCmdK,
    CmdK,
    AltK,
}

impl NavModeShortcut {
    pub const ALL: [Self; 3] = [Self::CtrlOrCmdK, Self::CmdK, Self::AltK];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CtrlOrCmdK => "ctrl-or-cmd-k",
            Self::CmdK => "cmd-k",
            Self::AltK => "alt-k",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|shortcut| shortcut.as_str() == s)
    }

    /// Key labels, as shown in the help overlay and the keyboard hints.
    pub fn keys(self) -> &'static [&'static str] {
        match self {
            Self::CtrlOrCmdK => &["Ctrl/Cmd", "K"],
            Self::CmdK => &["Cmd", "K"],
            Self::AltK => &["Alt/Option", "K"],
        }
    }

    pub fn label(self) -> String {
        self.keys().join("+")
    }

    /// Whether a keydown is this chord. `code` is the physical key: Option+K
    /// on macOS reports `key` as "˚", so Alt+K matches on `code` instead.
    pub fn matches(self, ctrl: bool, meta: bool, alt: bool, key: &str, code: &str) -> bool {
        let is_k = key.eq_ignore_ascii_case("k");
        match self {
            Self::CtrlOrCmdK => (ctrl || meta) && is_k,
            Self::CmdK => meta && !ctrl && is_k,
            Self::AltK => alt && !ctrl && !meta && code == "KeyK",
        }
    }
}

/// Load the Nav mode chord from localStorage (default: Ctrl/Cmd+K).
pub fn load_nav_mode_shortcut() -> NavModeShortcut {
    storage_get(NAV_MODE_SHORTCUT_STORAGE_KEY)
        .and_then(|v| NavModeShortcut::from_str(&v))
        .unwrap_or(NavModeShortcut::CtrlOrCmdK)
}

/// Save the Nav mode chord to localStorage.
pub fn save_nav_mode_shortcut(shortcut: NavModeShortcut) {
    storage_set(NAV_MODE_SHORTCUT_STORAGE_KEY, shortcut.as_str());
}

/// Where the session pill rail sits on the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailPosition {
    Top,
    Bottom,
    Left,
    Right,
}

impl RailPosition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// Parse a stored preference value. Accepts both the new four-value form
    /// (`top`/`bottom`/`left`/`right`) and the legacy two-value form
    /// (`horizontal` → top, `vertical` → left) so older browser local storage
    /// entries keep working without forcing the user to re-pick.
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "top" | "horizontal" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            "left" | "vertical" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }

    /// CSS class applied to the dashboard body wrapper.
    pub fn body_class(self) -> &'static str {
        match self {
            Self::Top => "rail-top",
            Self::Bottom => "rail-bottom",
            Self::Left => "rail-left",
            Self::Right => "rail-right",
        }
    }
}

/// Load the "group session rail by host" preference (default: off).
pub fn load_group_by_host() -> bool {
    load_bool_pref(SESSION_RAIL_GROUP_BY_HOST_STORAGE_KEY)
}

/// Save the "group session rail by host" preference to localStorage.
pub fn save_group_by_host(enabled: bool) {
    save_bool_pref(SESSION_RAIL_GROUP_BY_HOST_STORAGE_KEY, enabled);
}

/// Storage key for the working groups preference.
const WORKING_GROUPS_STORAGE_KEY: &str = "claude-portal-working-groups";

/// Load whether session navigation shows working groups (default: on).
pub fn load_working_groups_enabled() -> bool {
    storage_get(WORKING_GROUPS_STORAGE_KEY).as_deref() != Some("false")
}

/// Save the working-groups pane preference to localStorage.
pub fn save_working_groups_enabled(enabled: bool) {
    save_bool_pref(WORKING_GROUPS_STORAGE_KEY, enabled);
}

/// Minimum horizontal pill width. Compact preserves automatic shrinking;
/// the original 180px floor restores fixed-width tabs. Host groups must use
/// the same floor so their children cannot spill into the next group.
pub const COMPACT_PILL_WIDTH: u16 = 64;
pub const ORIGINAL_PILL_WIDTH: u16 = 180;
const PILL_WIDTH_STORAGE_KEY: &str = "claude-portal-pill-min-width";

pub fn load_pill_width() -> u16 {
    storage_get(PILL_WIDTH_STORAGE_KEY)
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(COMPACT_PILL_WIDTH)
        .clamp(COMPACT_PILL_WIDTH, ORIGINAL_PILL_WIDTH)
}

pub fn save_pill_width(width: u16) {
    storage_set(
        PILL_WIDTH_STORAGE_KEY,
        &width
            .clamp(COMPACT_PILL_WIDTH, ORIGINAL_PILL_WIDTH)
            .to_string(),
    );
}

const WAITING_OUTLINE_KEY: &str = "claude-portal-waiting-outline";

pub fn load_waiting_outline() -> bool {
    storage_get(WAITING_OUTLINE_KEY).as_deref() != Some("false")
}

pub fn save_waiting_outline(enabled: bool) {
    save_bool_pref(WAITING_OUTLINE_KEY, enabled);
}

const WORKING_PULSE_KEY: &str = "claude-portal-working-pulse";

pub fn load_working_pulse() -> u8 {
    storage_get(WORKING_PULSE_KEY)
        .and_then(|value| value.parse::<u8>().ok())
        .unwrap_or(25)
        .min(100)
}

pub fn save_working_pulse(value: u8) {
    storage_set(WORKING_PULSE_KEY, &value.min(100).to_string());
}

// Animate a translucent overlay independently of the pill's text and focus ring.
pub fn working_pulse_style(value: u8) -> String {
    let animation = if value == 0 {
        "none"
    } else {
        "session-working-pulse"
    };
    format!(
        "--working-pulse-opacity: {}; --working-pulse-animation: {animation}",
        f32::from(value) * 0.003
    )
}

/// Width of the session rail when it runs down the left or right side.
pub const MIN_SIDE_RAIL_WIDTH: u16 = 160;
pub const DEFAULT_SIDE_RAIL_WIDTH: u16 = 200;
pub const MAX_SIDE_RAIL_WIDTH: u16 = 480;
const SIDE_RAIL_WIDTH_STORAGE_KEY: &str = "claude-portal-side-rail-width";

pub fn load_side_rail_width() -> u16 {
    storage_get(SIDE_RAIL_WIDTH_STORAGE_KEY)
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(DEFAULT_SIDE_RAIL_WIDTH)
        .clamp(MIN_SIDE_RAIL_WIDTH, MAX_SIDE_RAIL_WIDTH)
}

pub fn save_side_rail_width(width: u16) {
    storage_set(
        SIDE_RAIL_WIDTH_STORAGE_KEY,
        &width
            .clamp(MIN_SIDE_RAIL_WIDTH, MAX_SIDE_RAIL_WIDTH)
            .to_string(),
    );
}

/// Maximum width of the transcript column. The top of the range means no
/// limit: the transcript fills the space beside the rail.
pub const MIN_READING_WIDTH: u16 = 600;
pub const FULL_READING_WIDTH: u16 = 2000;
const READING_WIDTH_STORAGE_KEY: &str = "claude-portal-reading-width";

pub fn load_reading_width() -> u16 {
    storage_get(READING_WIDTH_STORAGE_KEY)
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(FULL_READING_WIDTH)
        .clamp(MIN_READING_WIDTH, FULL_READING_WIDTH)
}

pub fn save_reading_width(width: u16) {
    storage_set(
        READING_WIDTH_STORAGE_KEY,
        &width
            .clamp(MIN_READING_WIDTH, FULL_READING_WIDTH)
            .to_string(),
    );
}

/// The `--reading-width` value for a stored reading width.
pub fn reading_width_css(width: u16) -> String {
    if width >= FULL_READING_WIDTH {
        "100%".to_string()
    } else {
        format!("{width}px")
    }
}

/// Load rail position preference from localStorage (default: left).
pub fn load_rail_position() -> RailPosition {
    storage_get(RAIL_ORIENTATION_STORAGE_KEY)
        .and_then(|v| RailPosition::from_str(&v))
        .unwrap_or(RailPosition::Left)
}

/// Save rail position preference to localStorage.
pub fn save_rail_position(position: RailPosition) {
    storage_set(RAIL_ORIENTATION_STORAGE_KEY, position.as_str());
}

/// Load the last actively focused session from localStorage. The stored value
/// is a bare id, so it always names a home-portal session.
pub fn load_last_active_session(user: Option<Uuid>) -> Option<SessionKey> {
    let key = crate::portal_client::PortalClient::home_for(user?)
        .storage_key(LAST_ACTIVE_SESSION_STORAGE_KEY)?;
    storage_get(&key)
        .and_then(|value| Uuid::parse_str(&value).ok())
        .map(SessionKey::home)
}

/// Save the last actively focused session to localStorage. Only home sessions
/// are persisted: the stored bare id cannot name another portal.
pub fn save_last_active_session(session: SessionKey, user: Option<Uuid>) {
    let Some(key) = user.and_then(|user| {
        crate::portal_client::PortalClient::home_for(user)
            .storage_key(LAST_ACTIVE_SESSION_STORAGE_KEY)
    }) else {
        return;
    };
    if session.conn == ConnId::HOME {
        storage_set(&key, &session.id.to_string());
    }
}

/// Load hidden sessions from localStorage. The stored set holds bare ids, so
/// every entry names a home-portal session.
pub fn load_hidden_sessions(user: Option<Uuid>) -> HashSet<SessionKey> {
    let Some(key) = user.and_then(|user| {
        crate::portal_client::PortalClient::home_for(user).storage_key(HIDDEN_SESSIONS_STORAGE_KEY)
    }) else {
        return HashSet::new();
    };
    storage_get(&key)
        .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
        .map(|ids| {
            ids.iter()
                .filter_map(|s| Uuid::parse_str(s).ok())
                .map(SessionKey::home)
                .collect()
        })
        .unwrap_or_default()
}

/// Save hidden sessions to localStorage. Only home sessions are persisted, for
/// the same reason as [`save_last_active_session`].
pub fn save_hidden_sessions(hidden: &HashSet<SessionKey>, user: Option<Uuid>) {
    let Some(key) = user.and_then(|user| {
        crate::portal_client::PortalClient::home_for(user).storage_key(HIDDEN_SESSIONS_STORAGE_KEY)
    }) else {
        return;
    };
    let ids: Vec<String> = hidden
        .iter()
        .filter(|key| key.conn == ConnId::HOME)
        .map(|key| key.id.to_string())
        .collect();
    if let Ok(json) = serde_json::to_string(&ids) {
        storage_set(&key, &json);
    }
}

/// Format permission input for display.
///
/// `input` is a `serde_json::Value` because the cross-agent
/// `ServerToClient::PermissionRequest` wire envelope carries both
/// claude-side tool inputs (whose typed shape lives in `claude-codes`)
/// and codex-side typed `CodexPermissionInput` envelopes. Both sides
/// parse into typed SDK/shared shapes so field-name changes break at
/// compile time instead of silently falling through display code.
pub fn format_permission_input(tool_name: &str, input: &serde_json::Value) -> String {
    // Codex-side: try to round-trip the typed envelope first. Closes #731.
    // An unrecognised `tool` (a newer proxy, or a Claude input that happens to
    // carry a `tool` field) falls through to the generic formatter.
    if let Ok(codex_input) = serde_json::from_value::<shared::CodexPermissionInput>(input.clone()) {
        if codex_input != shared::CodexPermissionInput::Unknown {
            return format_codex_permission_input(&codex_input);
        }
    }

    format_claude_permission_input(tool_name, input)
}

/// Pretty-print a permission input, falling back to its debug form when
/// pretty-printing fails.
fn pretty_input<T: serde::Serialize + std::fmt::Debug + ?Sized>(input: &T) -> String {
    serde_json::to_string_pretty(input).unwrap_or_else(|_| format!("{:?}", input))
}

/// Render a Claude-side permission tool input from the SDK's named,
/// typed `ToolInput` parser.
fn format_claude_permission_input(tool_name: &str, input: &serde_json::Value) -> String {
    match ToolInput::from_named_input(tool_name, input.clone()) {
        ToolInput::Bash(bash) => format!("$ {}", bash.command),
        ToolInput::Read(read) => read.file_path,
        ToolInput::Edit(edit) => edit.file_path,
        ToolInput::Write(write) => write.file_path,
        _ => pretty_input(input),
    }
}

/// Render a typed `CodexPermissionInput` into a one-line (or short
/// multi-line) summary for the permission card. Mirrors the previous
/// per-`tool_name` arms in [`format_permission_input`], but dispatches
/// on the typed variant so field-name changes break at compile time.
fn format_codex_permission_input(input: &shared::CodexPermissionInput) -> String {
    use shared::CodexPermissionInput as C;
    match input {
        C::FileChange {
            item_id,
            paths,
            reason,
            grant_root,
        } => {
            let mut lines = if paths.is_empty() {
                vec![
                    "File change".to_string(),
                    format!("Item: `{}`", item_id),
                    "(diff streamed above under this item id)".to_string(),
                ]
            } else {
                let mut lines = vec![format!("File change {} file(s):", paths.len())];
                lines.extend(paths.iter().map(|p| format!("  {}", p)));
                lines
            };
            if let Some(r) = non_empty(reason.as_deref()) {
                lines.push(format!("Reason: {}", r));
            }
            if let Some(g) = non_empty(grant_root.as_deref()) {
                lines.push(format!("Grant root: {}", g));
            }
            lines.join("\n")
        }
        C::ApplyPatch { file_changes, .. } => {
            let paths: Vec<String> = file_changes.keys().cloned().collect();
            if paths.is_empty() {
                pretty_input(file_changes)
            } else {
                format!("Patch {} file(s):\n  {}", paths.len(), paths.join("\n  "))
            }
        }
        C::Bash {
            command,
            reason,
            network_approval_context,
            ..
        } => {
            let mut details = vec![format!("$ {command}")];
            if let Some(reason) = reason {
                details.push(format!("Reason: {reason}"));
            }
            if let Some(network) = network_approval_context {
                details.push(format!(
                    "Network destination: {} ({})",
                    network.host, network.protocol
                ));
            }
            details.join("\n")
        }
        C::ExecCommand { command, .. } => format!("$ {command}"),
        C::Permissions { reason, .. } => non_empty(reason.as_deref())
            .map(|s| s.to_string())
            .unwrap_or_else(|| pretty_input(input)),
        C::McpElicitation { server_name } => non_empty(Some(server_name.as_str()))
            .map(|s| format!("MCP server `{}` is asking for input", s))
            .unwrap_or_else(|| "MCP server is asking for input".to_string()),
        C::AskUserQuestion { .. } => {
            // The AskUserQuestion renderer is invoked elsewhere in the
            // permission dialog; this code path is only hit for the
            // standard-permission summary preview, so fall back to the
            // typed pretty-print.
            pretty_input(input)
        }
        C::Unknown => pretty_input(input),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        format_permission_input, reading_width_css, NavModeShortcut, FULL_READING_WIDTH,
        MIN_READING_WIDTH,
    };

    #[test]
    fn nav_mode_shortcut_round_trips_through_storage_form() {
        for shortcut in NavModeShortcut::ALL {
            assert_eq!(NavModeShortcut::from_str(shortcut.as_str()), Some(shortcut));
        }
        assert_eq!(NavModeShortcut::from_str("bogus"), None);
    }

    #[test]
    fn ctrl_or_cmd_k_matches_either_modifier() {
        let s = NavModeShortcut::CtrlOrCmdK;
        assert!(s.matches(true, false, false, "k", "KeyK"));
        assert!(s.matches(false, true, false, "K", "KeyK"));
        assert!(!s.matches(false, false, false, "k", "KeyK"));
    }

    #[test]
    fn cmd_k_leaves_ctrl_k_for_kill_line() {
        let s = NavModeShortcut::CmdK;
        assert!(s.matches(false, true, false, "k", "KeyK"));
        assert!(!s.matches(true, false, false, "k", "KeyK"));
        assert!(!s.matches(true, true, false, "k", "KeyK"));
    }

    #[test]
    fn alt_k_matches_physical_key_even_when_option_changes_the_character() {
        let s = NavModeShortcut::AltK;
        assert!(s.matches(false, false, true, "k", "KeyK"));
        // macOS Option+K types a ring above, so `key` is not "k".
        assert!(s.matches(false, false, true, "\u{2da}", "KeyK"));
        assert!(!s.matches(true, false, false, "k", "KeyK"));
        assert!(!s.matches(true, false, true, "k", "KeyK"));
    }

    #[test]
    fn format_claude_bash_permission_uses_typed_tool_input() {
        let input = serde_json::json!({ "command": "cargo test -p frontend" });
        assert_eq!(
            format_permission_input("Bash", &input),
            "$ cargo test -p frontend"
        );
    }

    #[test]
    fn format_claude_file_permissions_use_typed_tool_input() {
        let read = serde_json::json!({ "file_path": "/tmp/a.txt" });
        let edit = serde_json::json!({
            "file_path": "/tmp/b.txt",
            "old_string": "old",
            "new_string": "new"
        });
        let write = serde_json::json!({
            "file_path": "/tmp/c.txt",
            "content": "body"
        });

        assert_eq!(format_permission_input("Read", &read), "/tmp/a.txt");
        assert_eq!(format_permission_input("Edit", &edit), "/tmp/b.txt");
        assert_eq!(format_permission_input("Write", &write), "/tmp/c.txt");
    }

    #[test]
    fn format_claude_permission_falls_back_for_malformed_named_input() {
        let input = serde_json::json!({ "cmd": "not the Bash field" });
        assert_eq!(
            format_permission_input("Bash", &input),
            serde_json::to_string_pretty(&input).unwrap()
        );
    }

    #[test]
    fn format_codex_permission_still_uses_typed_envelope_first() {
        let input = serde_json::json!({
            "tool": "bash",
            "command": "ls",
            "cwd": "/tmp"
        });
        assert_eq!(format_permission_input("Bash", &input), "$ ls");
    }

    #[test]
    fn format_codex_file_change_permission_prefers_paths() {
        let input = serde_json::json!({
            "tool": "fileChange",
            "itemId": "fc1",
            "paths": ["src/main.rs", "tests/app.rs"],
            "reason": "needs approval"
        });

        assert_eq!(
            format_permission_input("FileChange", &input),
            "File change 2 file(s):\n  src/main.rs\n  tests/app.rs\nReason: needs approval"
        );
    }

    #[test]
    fn format_codex_file_change_omits_whitespace_only_reason_and_grant_root() {
        let input = serde_json::json!({
            "tool": "fileChange",
            "itemId": "fc1",
            "paths": ["src/main.rs"],
            "reason": "   ",
            "grantRoot": "  "
        });

        assert_eq!(
            format_permission_input("FileChange", &input),
            "File change 1 file(s):\n  src/main.rs"
        );
    }

    #[test]
    fn format_mcp_elicitation_omits_blank_server_name() {
        let blank = serde_json::json!({
            "tool": "mcpElicitation",
            "serverName": "   "
        });
        assert_eq!(
            format_permission_input("McpElicitation", &blank),
            "MCP server is asking for input"
        );

        let named = serde_json::json!({
            "tool": "mcpElicitation",
            "serverName": "github"
        });
        assert_eq!(
            format_permission_input("McpElicitation", &named),
            "MCP server `github` is asking for input"
        );
    }

    #[test]
    fn format_codex_file_change_omits_empty_reason_and_grant_root() {
        let input = serde_json::json!({
            "tool": "fileChange",
            "itemId": "fc1",
            "paths": ["src/main.rs"],
            "reason": "",
            "grantRoot": ""
        });

        assert_eq!(
            format_permission_input("FileChange", &input),
            "File change 1 file(s):\n  src/main.rs"
        );
    }

    #[test]
    fn reading_width_at_the_top_of_the_range_is_unlimited() {
        assert_eq!(reading_width_css(FULL_READING_WIDTH), "100%");
        assert_eq!(reading_width_css(MIN_READING_WIDTH), "600px");
        assert_eq!(reading_width_css(820), "820px");
    }
}
