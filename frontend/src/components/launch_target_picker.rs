//! Shared host, agent, and directory selectors for interactive and scheduled
//! launches. Keeping the controls in one component prevents the scheduler from
//! drifting back to free-form host/path fields when launcher behavior changes.

use crate::components::model_select::model_cli_args;
use crate::components::skip_permissions::{auto_mode_args, skip_permissions_args};
use crate::utils::FetchError;
use gloo::timers::callback::Timeout;
use shared::api::shared_hosts::{HostLaunchBlock, SharedHostInfo};
use shared::api::{DashboardRequest, DashboardResponse, DirectoryListingResponse};
use shared::{AgentInstall, AgentType, DirectoryEntry, LauncherInfo};
use std::collections::HashMap;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;
use yew::prelude::*;

pub const CONNECT_NEW: &str = "__install__";

/// The directory every session on a shared computer runs in.
pub const SHARED_WORKSPACE: &str = "/workspace";

pub fn launch_block_label(block: HostLaunchBlock) -> &'static str {
    match block {
        HostLaunchBlock::Offline => "offline",
        HostLaunchBlock::Draining => "draining: no new sessions",
        HostLaunchBlock::AtCapacity => "at capacity",
    }
}

/// Why `host` cannot take a session right now, if it cannot. The server
/// re-checks admission on every launch and every scheduled run.
pub fn unavailable_reason(host: &SharedHostInfo) -> Option<&'static str> {
    match host.ineligible_reason {
        Some(block) => Some(launch_block_label(block)),
        None if !host.can_launch => Some("unavailable"),
        None => None,
    }
}

/// The first shared computer that can take a session now.
pub fn first_launchable(hosts: &[SharedHostInfo]) -> Option<Uuid> {
    hosts
        .iter()
        .find(|host| host.can_launch)
        .map(|host| host.id)
}

/// Schedules name their target by hostname; a shared computer is named
/// `shared/<host id>`, which the server dispatches centrally.
const SHARED_HOSTNAME_PREFIX: &str = "shared/";

pub fn shared_hostname(id: Uuid) -> String {
    format!("{SHARED_HOSTNAME_PREFIX}{id}")
}

/// The shared computer a schedule hostname names, if it names one.
pub fn shared_host_id(hostname: &str) -> Option<Uuid> {
    hostname.strip_prefix(SHARED_HOSTNAME_PREFIX)?.parse().ok()
}

/// The shared computer `selected` names, if it is one.
pub fn selected_shared(
    hosts: &[SharedHostInfo],
    selected: Option<Uuid>,
) -> Option<&SharedHostInfo> {
    selected.and_then(|id| hosts.iter().find(|host| host.id == id))
}

fn agent_installed(installs: &[AgentInstall], agent_type: AgentType) -> Option<bool> {
    installs
        .iter()
        .find(|install| install.agent_type == agent_type)
        .map(|install| install.installed)
}

#[derive(Properties, PartialEq)]
pub struct LauncherTargetSelectProps {
    pub launchers: Vec<LauncherInfo>,
    /// Shared computers to offer after the personal launchers. One that cannot
    /// take a session now is listed with its reason, and is disabled unless
    /// `schedule` is set.
    #[prop_or_default]
    pub shared_hosts: Vec<SharedHostInfo>,
    /// Scheduling targets future runs, so a computer that is busy or offline
    /// now stays selectable; each run is admitted when it fires.
    #[prop_or(false)]
    pub schedule: bool,
    pub selected: Option<Uuid>,
    pub on_change: Callback<Event>,
    #[prop_or(false)]
    pub include_connect_new: bool,
    #[prop_or(false)]
    pub connect_new_selected: bool,
    #[prop_or(false)]
    pub show_hostname: bool,
    #[prop_or(false)]
    pub show_version: bool,
    #[prop_or_default]
    pub offline_hostname: Option<String>,
}

#[function_component(LauncherTargetSelect)]
pub fn launcher_target_select(props: &LauncherTargetSelectProps) -> Html {
    let selected_info = props.selected.and_then(|id| {
        props
            .launchers
            .iter()
            .find(|launcher| launcher.launcher_id == id)
    });

    html! {
        <div class="launch-field">
            <label>{ "Host" }</label>
            <select class="launcher-select" onchange={props.on_change.clone()}>
                if selected_info.is_none() && selected_shared(&props.shared_hosts, props.selected).is_none() {
                    if let Some(hostname) = &props.offline_hostname {
                        <option value="" selected=true>{ format!("{hostname} (offline)") }</option>
                    }
                }
                { for props.launchers.iter().map(|launcher| {
                    let label = if props.show_hostname {
                        format!("{} — {}", launcher.launcher_name, launcher.hostname)
                    } else {
                        launcher.launcher_name.clone()
                    };
                    html! {
                        <option value={launcher.launcher_id.to_string()} selected={props.selected == Some(launcher.launcher_id)}>
                            { label }
                        </option>
                    }
                }) }
                if !props.shared_hosts.is_empty() {
                    <optgroup label="Shared computers">
                        { for props.shared_hosts.iter().map(|host| {
                            let reason = unavailable_reason(host);
                            let label = match reason {
                                Some(reason) => format!("{} ({reason})", host.name),
                                None => host.name.clone(),
                            };
                            html! {
                                <option
                                    value={host.id.to_string()}
                                    selected={props.selected == Some(host.id)}
                                    disabled={reason.is_some() && !props.schedule}
                                >
                                    { label }
                                </option>
                            }
                        }) }
                    </optgroup>
                }
                if props.include_connect_new && !(props.launchers.is_empty() && props.shared_hosts.is_empty()) {
                    <option disabled=true value="">{ "──────────────" }</option>
                }
                if props.include_connect_new {
                    <option value={CONNECT_NEW} selected={props.connect_new_selected}>{ "+ Connect New Host" }</option>
                }
            </select>
            if let Some(host) = selected_shared(&props.shared_hosts, props.selected) {
                <span class="launcher-subtitle">
                    { format!(
                        "Shared by {} · {}/{} running · runs in {SHARED_WORKSPACE}",
                        host.owner_display, host.running, host.max_sessions
                    ) }
                </span>
                if let Some(reason) = unavailable_reason(host) {
                    <div class="launch-note launch-note-warn">
                        { if props.schedule {
                            format!("Unavailable right now ({reason}). Each run starts only if this computer can take a session when it fires.")
                        } else {
                            format!("This computer can't take a new session right now ({reason}).")
                        } }
                    </div>
                }
            } else if let Some(info) = selected_info {
                <span class="launcher-subtitle">
                    { format!(
                        "{} running{}",
                        info.running_sessions,
                        if props.show_version && !info.version.is_empty() {
                            format!(" · v{}", info.version)
                        } else {
                            String::new()
                        },
                    ) }
                </span>
            }
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct AgentTargetSelectProps {
    pub selected: AgentType,
    pub installs: Vec<AgentInstall>,
    pub probing: bool,
    pub on_change: Callback<Event>,
    /// The agents to offer.
    #[prop_or(&ALL_AGENTS)]
    pub agents: &'static [AgentType],
}

const ALL_AGENTS: [AgentType; 4] = [
    AgentType::Claude,
    AgentType::Codex,
    AgentType::Muse,
    AgentType::Antigravity,
];

/// The agents bundled on shared computers.
pub const SHARED_AGENTS: [AgentType; 2] = [AgentType::Claude, AgentType::Codex];

#[function_component(AgentTargetSelect)]
pub fn agent_target_select(props: &AgentTargetSelectProps) -> Html {
    let label = |agent: AgentType| match agent_installed(&props.installs, agent) {
        Some(false) => format!("{} (not installed)", agent.display_name()),
        _ => agent.display_name().to_string(),
    };
    let missing = agent_installed(&props.installs, props.selected) == Some(false);

    html! {
        <>
            <div class="launch-field">
                <label>{ "Agent" }</label>
                <select class="launcher-select" onchange={props.on_change.clone()}>
                    { for props.agents.iter().map(|agent| html! {
                        <option value={agent.as_str()} selected={props.selected == *agent}>{ label(*agent) }</option>
                    }) }
                </select>
            </div>
            if missing {
                <div class="launch-note launch-note-warn">
                    { format!("{} isn't installed on this host — runs will fail to start.", props.selected.display_name()) }
                </div>
            } else if props.probing && props.installs.is_empty() {
                <div class="launch-note">{ "Checking installed agents..." }</div>
            }
            if props.selected == AgentType::Muse {
                <div class="launch-note launch-note-warn">{ "Muse support is highly experimental." }</div>
            }
            if props.selected == AgentType::Antigravity {
                <div class="launch-note launch-note-warn">
                    { "Antigravity supports workspace edits and shell commands. It requires GEMINI_API_KEY or Vertex ADC on the launcher host." }
                </div>
            }
        </>
    }
}

#[derive(Properties, PartialEq)]
pub struct DirectoryTargetSelectProps {
    pub path: String,
    pub breadcrumbs: Vec<(String, String)>,
    pub listing: Html,
    pub on_path_input: Callback<InputEvent>,
    pub on_path_keydown: Callback<KeyboardEvent>,
    pub on_navigate: Callback<String>,
    #[prop_or_default]
    pub browser_class: Classes,
    #[prop_or_default]
    pub collapsible_browser: bool,
}

#[function_component(DirectoryTargetSelect)]
pub fn directory_target_select(props: &DirectoryTargetSelectProps) -> Html {
    let browser = html! {
        <>
            <div class="dir-breadcrumb">
                { for props.breadcrumbs.iter().enumerate().map(|(index, (full_path, label))| {
                    let path = full_path.clone();
                    let is_last = index + 1 == props.breadcrumbs.len();
                    let on_navigate = props.on_navigate.clone();
                    let onclick = Callback::from(move |event: MouseEvent| {
                        event.prevent_default();
                        on_navigate.emit(path.clone());
                    });
                    html! {
                        <>
                            if index > 0 { <span class="dir-breadcrumb-sep">{ "/" }</span> }
                            <a class={classes!("dir-breadcrumb-seg", is_last.then_some("active"))} href="#" {onclick}>{ label }</a>
                        </>
                    }
                }) }
            </div>
            <div class={classes!("dir-browser", props.browser_class.clone())}>{ props.listing.clone() }</div>
        </>
    };
    html! {
        <div class="launch-field">
            <label>{ "Directory (home folder only)" }</label>
            <input
                type="text"
                class="dir-path-input"
                placeholder="~/project"
                value={props.path.clone()}
                oninput={props.on_path_input.clone()}
                onkeydown={props.on_path_keydown.clone()}
                required=true
            />
            if props.collapsible_browser {
                <details class="launch-disclosure">
                    <summary>{"Browse folders"}</summary>
                    { browser }
                </details>
            } else {
                { browser }
            }
        </div>
    }
}

/// Storage key for the last-used launcher (machine) in localStorage (#1326).
const LAST_LAUNCHER_STORAGE_KEY: &str = "claude-portal-last-launcher";

/// Storage key for the per-launcher last-used launch directories (#1326): a
/// JSON object mapping launcher id -> directory. A remembered directory is a
/// path on a *specific* machine, so it must only ever be applied back to that
/// machine — keying by launcher id prevents restoring a path onto the wrong
/// host (or silently falling back to home) on multi-launcher setups.
const LAST_LAUNCH_DIRS_STORAGE_KEY: &str = "claude-portal-last-launch-dirs";

/// Load the last-used launcher (machine) id. Returns `None` when nothing is
/// remembered so callers can fall back to the first connected launcher.
pub fn load_last_launcher() -> Option<Uuid> {
    crate::utils::storage_get(LAST_LAUNCHER_STORAGE_KEY).and_then(|v| Uuid::parse_str(&v).ok())
}

/// Persist the last-used launcher (machine) id.
pub fn save_last_launcher(launcher_id: Uuid) {
    crate::utils::storage_set(LAST_LAUNCHER_STORAGE_KEY, &launcher_id.to_string());
}

/// Load the whole launcher-id -> directory map (defaults to empty).
fn load_last_launch_dirs() -> HashMap<String, String> {
    crate::utils::storage_get(LAST_LAUNCH_DIRS_STORAGE_KEY)
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

/// Load the last-used launch directory for a specific launcher (machine).
/// Returns `None` when nothing is remembered for that machine so callers can
/// fall back to the launcher's home (`~`).
pub fn load_last_launch_dir_for(launcher_id: Uuid) -> Option<String> {
    load_last_launch_dirs()
        .remove(&launcher_id.to_string())
        .filter(|v| shared::strings::is_non_empty(v))
}

/// Persist the last-used launch directory for a specific launcher (machine),
/// so reopening the dialog on that machine defaults to where the user last
/// launched from *there* (#1326).
pub fn save_last_launch_dir_for(launcher_id: Uuid, dir: &str) {
    let mut dirs = load_last_launch_dirs();
    dirs.insert(launcher_id.to_string(), dir.to_string());
    if let Ok(json) = serde_json::to_string(&dirs) {
        crate::utils::storage_set(LAST_LAUNCH_DIRS_STORAGE_KEY, &json);
    }
}

/// Fetch the current install state for agent CLIs from the given launcher.
/// Stores the result in `agents` and clears `probing` when done.
pub fn probe_agents_for(
    launcher_id: Uuid,
    agents: UseStateHandle<Vec<AgentInstall>>,
    probing: UseStateHandle<bool>,
) {
    probing.set(true);
    spawn_local(async move {
        match crate::dashboard_rpc::probe(launcher_id).await {
            Ok(body) => {
                agents.set(body.agents);
            }
            Err(_) => {
                // Probe failures: leave the install list empty. The UI will
                // treat unknown as "not blocking" — better to let the user
                // try and see the spawn-time error than to over-block.
                agents.set(Vec::new());
            }
        }
        probing.set(false);
    });
}

/// Assemble CLI arguments from the shared launch/schedule form controls.
///
/// Picker args go first so an explicit `--model` / `-c model=…` in `extra_args`
/// still wins (both CLIs take the last occurrence).
pub fn build_launch_cli_args(
    agent_type: AgentType,
    model_arg: &str,
    extra_args: &str,
    skip_permissions: bool,
    auto_mode: bool,
) -> Vec<String> {
    let mut args = model_cli_args(agent_type, model_arg);
    args.extend(extra_args.split_whitespace().map(String::from));
    if skip_permissions {
        args.extend(
            skip_permissions_args(agent_type)
                .iter()
                .map(|arg| arg.to_string()),
        );
    } else if let Some(mode_args) = auto_mode_args(agent_type).filter(|_| auto_mode) {
        args.extend(mode_args.iter().map(|arg| arg.to_string()));
    }
    args
}

/// One row in the directory browser: folder/file icon plus name, with an
/// optional click handler (folders navigate; files are inert).
pub fn dir_entry(is_dir: bool, name: &str, onclick: Option<Callback<MouseEvent>>) -> Html {
    let (class, icon) = if is_dir {
        ("dir-entry dir-entry-folder", "\u{1F4C1}")
    } else {
        ("dir-entry dir-entry-file", "\u{1F4C4}")
    };
    html! {
        <div {class} {onclick}>
            <span class="dir-entry-icon">{ icon }</span>
            <span class="dir-entry-name" title={name.to_string()}>{ name }</span>
        </div>
    }
}

/// Bundles the directory-browser state handles so they travel together.
#[derive(Clone)]
pub struct DirBrowser {
    pub path: UseStateHandle<String>,
    pub home_root: UseStateHandle<Option<String>>,
    pub entries: UseStateHandle<Vec<DirectoryEntry>>,
    pub loading: UseStateHandle<bool>,
    pub error: UseStateHandle<Option<String>>,
}

/// Initialize the five state handles that back a [`DirBrowser`].
#[hook]
pub fn use_dir_browser() -> DirBrowser {
    DirBrowser {
        path: use_state(|| "~".to_string()),
        home_root: use_state(|| None::<String>),
        entries: use_state(Vec::<DirectoryEntry>::new),
        loading: use_state(|| false),
        error: use_state(|| None::<String>),
    }
}

/// Shared callbacks wiring a [`DirBrowser`] to [`DirectoryTargetSelect`].
pub struct DirBrowserCallbacks {
    pub on_path_input: Callback<InputEvent>,
    pub on_path_keydown: Callback<KeyboardEvent>,
    pub on_navigate: Callback<String>,
}

/// Build debounced path-input, Tab-completion, and clamped-navigation callbacks
/// for a [`DirBrowser`] bound to `selected_launcher`.
#[hook]
pub fn use_dir_browser_controls(
    dir: &DirBrowser,
    selected_launcher: UseStateHandle<Option<Uuid>>,
) -> DirBrowserCallbacks {
    let debounce_handle = use_mut_ref(|| None::<Timeout>);

    let on_path_input = {
        let selected_launcher = selected_launcher.clone();
        let dir = dir.clone();
        let debounce_handle = debounce_handle.clone();
        Callback::from(move |e: InputEvent| {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                let path = input.value();
                dir.path.set(path.clone());
                if let Some(launcher_id) = *selected_launcher {
                    let dir = dir.clone();
                    // User is typing — don't overwrite the input on resolve.
                    *debounce_handle.borrow_mut() = Some(Timeout::new(300, move || {
                        dir.fetch(launcher_id, path, false);
                    }));
                }
            }
        })
    };

    let on_navigate = {
        let selected_launcher = selected_launcher.clone();
        let dir = dir.clone();
        Callback::from(move |path: String| {
            let path = clamp_to_home(path, (*dir.home_root).as_deref());
            dir.navigate(*selected_launcher, path);
        })
    };

    let on_path_keydown = {
        let dir = dir.clone();
        let on_navigate = on_navigate.clone();
        Callback::from(move |e: KeyboardEvent| {
            if e.key() == "Tab" {
                if let Some(child) = tab_complete_dir(&dir.path, &dir.entries) {
                    e.prevent_default();
                    on_navigate.emit(child);
                }
            }
        })
    };

    DirBrowserCallbacks {
        on_path_input,
        on_path_keydown,
        on_navigate,
    }
}

impl DirBrowser {
    /// Navigate to `path`: update the path bar and fetch the listing.
    /// Use this for breadcrumb clicks, directory clicks, and launcher changes.
    pub fn navigate(&self, launcher_id: Option<Uuid>, path: String) {
        self.path.set(path.clone());
        if let Some(lid) = launcher_id {
            self.fetch(lid, path, true);
        }
    }

    /// Fetch a directory listing for `path` from `launcher_id`.
    /// Pass `update_path = true` when navigating so the path bar is updated to
    /// the server-resolved path (e.g. `~` → `/home/user/`).
    /// Pass `false` when the user is mid-typing so their input isn't overwritten.
    pub fn fetch(&self, launcher_id: Uuid, path: String, update_path: bool) {
        let browser = self.clone();
        browser.loading.set(true);
        browser.error.set(None);
        spawn_local(async move {
            match fetch_listing(launcher_id, &path).await {
                Ok(listing) => {
                    if update_path && (path == "~" || path == "~/") {
                        browser.home_root.set(listing.resolved_path.clone());
                    }
                    browser.entries.set(listing.entries);
                    if update_path {
                        if let Some(resolved) = listing.resolved_path {
                            browser.path.set(resolved);
                        } else {
                            browser.path.set(path);
                        }
                    }
                }
                Err(e) => browser.error.set(Some(listing_error_message(&e))),
            }
            browser.loading.set(false);
        });
    }

    /// Initial load when the dialog opens (or a launcher is auto-selected):
    /// resolve `~` first so `home_root` is established (the launch home-scope
    /// check needs it), then, if a directory was remembered from a previous
    /// launch (#1326) and it still exists under home, navigate into it.
    /// Falls back to home when nothing is remembered or the remembered
    /// directory is gone / unreadable / outside home.
    pub fn fetch_initial(&self, launcher_id: Uuid, remembered: Option<String>) {
        let browser = self.clone();
        browser.loading.set(true);
        browser.error.set(None);
        spawn_local(async move {
            // Step 1: resolve home to establish `home_root`.
            let home = match fetch_listing(launcher_id, "~").await {
                Ok(listing) => listing,
                Err(e) => {
                    browser.error.set(Some(listing_error_message(&e)));
                    browser.loading.set(false);
                    return;
                }
            };
            browser.home_root.set(home.resolved_path.clone());
            let home_path = home
                .resolved_path
                .clone()
                .unwrap_or_else(|| "~".to_string());

            // Step 2: if a distinct directory is remembered, try to load it.
            let target = remembered.filter(|d| {
                !d.is_empty()
                    && d != "~"
                    && d != "~/"
                    && Some(d.as_str()) != home.resolved_path.as_deref()
            });
            if let Some(dir) = target {
                if let Ok(listing) = fetch_listing(launcher_id, &dir).await {
                    browser.entries.set(listing.entries);
                    browser.path.set(listing.resolved_path.unwrap_or(dir));
                    browser.loading.set(false);
                    return;
                }
                // Remembered directory unavailable — fall through to home.
            }
            browser.entries.set(home.entries);
            browser.path.set(home_path);
            browser.loading.set(false);
        });
    }
}

/// Request a directory listing for `path` from `launcher_id`.
async fn fetch_listing(
    launcher_id: Uuid,
    path: &str,
) -> Result<DirectoryListingResponse, FetchError> {
    match crate::dashboard_rpc::request(DashboardRequest::ListDirectories {
        launcher_id,
        path: path.into(),
    })
    .await
    .map_err(|e| FetchError::Status(e.status))?
    {
        DashboardResponse::Directories(listing) => Ok(listing),
        _ => Err(FetchError::Decode("Unexpected directory reply".into())),
    }
}

/// Map a directory-listing fetch error to a user-facing message.
fn listing_error_message(err: &FetchError) -> String {
    match err {
        FetchError::Decode(_) => "Failed to parse response".to_string(),
        FetchError::Status(400) => "Path not found, not readable, or outside home".to_string(),
        FetchError::Status(504) => "Launcher not responding".to_string(),
        FetchError::Status(status) => format!("Error {}", status),
        FetchError::Network(e) => format!("Request failed: {}", e),
    }
}

/// Build breadcrumb `(full_path, label)` segments rooted at `home_root`.
pub fn build_breadcrumbs(path: &str, home_root: Option<&str>) -> Vec<(String, String)> {
    let Some(home_root) = home_root else {
        return vec![("~".to_string(), "~".to_string())];
    };
    let root = ensure_trailing_slash(home_root);
    let mut segments = vec![(root.clone(), "~".to_string())];
    let relative = path
        .strip_prefix(&root)
        .unwrap_or("")
        .trim_start_matches('/');
    if !relative.is_empty() {
        let mut built = root;
        for part in relative
            .split('/')
            .filter(|part| shared::strings::is_non_empty(part))
        {
            built.push_str(part);
            built.push('/');
            segments.push((built.clone(), part.to_string()));
        }
    }
    segments
}

/// If `entries` contains exactly one directory, return its completed child path.
pub fn tab_complete_dir(path: &str, entries: &[DirectoryEntry]) -> Option<String> {
    let mut dirs = entries.iter().filter(|entry| entry.is_dir);
    let only = dirs.next()?;
    if dirs.next().is_some() {
        return None;
    }
    Some(child_dir_path(path, &only.name))
}

fn child_dir_path(current_path: &str, name: &str) -> String {
    let base = if current_path.ends_with('/') {
        current_path.to_string()
    } else {
        parent_path(current_path)
    };
    format!("{base}{name}/")
}

/// Render the directory listing body shared by launch and schedule dialogs.
pub fn render_dir_listing(
    dir: &DirBrowser,
    on_navigate: &Callback<String>,
    empty_message: &'static str,
    inline_error: bool,
) -> Html {
    if *dir.loading {
        return html! { <div class="dir-loading">{ "Loading..." }</div> };
    }
    if let Some(error) = &*dir.error {
        return if inline_error {
            html! { <div class="dir-error-msg">{ error }</div> }
        } else {
            Html::default()
        };
    }
    if dir.entries.is_empty() {
        return html! { <div class="dir-empty">{ empty_message }</div> };
    }
    let parent = clamp_to_home(parent_path(&dir.path), (*dir.home_root).as_deref());
    let on_up = {
        let on_navigate = on_navigate.clone();
        Callback::from(move |_: MouseEvent| on_navigate.emit(parent.clone()))
    };
    let entries_html = dir
        .entries
        .iter()
        .map(|entry| {
            let onclick = entry.is_dir.then(|| {
                let child = child_dir_path(&dir.path, &entry.name);
                let on_navigate = on_navigate.clone();
                Callback::from(move |_: MouseEvent| on_navigate.emit(child.clone()))
            });
            dir_entry(entry.is_dir, &entry.name, onclick)
        })
        .collect::<Html>();
    html! {
        <>
            { dir_entry(true, "..", Some(on_up)) }
            { entries_html }
        </>
    }
}

pub fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => format!("{}/", &trimmed[..idx]),
    }
}

pub fn clamp_to_home(path: String, home_root: Option<&str>) -> String {
    let Some(home_root) = home_root else {
        return path;
    };
    let root = ensure_trailing_slash(home_root);
    if path == "/" || !path.starts_with(&root) {
        root
    } else {
        path
    }
}

pub fn ensure_trailing_slash(path: &str) -> String {
    if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{}/", path)
    }
}

pub fn is_path_home_scoped(path: &str, home_root: Option<&str>) -> bool {
    if path == "~" || path.starts_with("~/") {
        return true;
    }

    let Some(home_root) = home_root else {
        return !path.starts_with('/');
    };
    path.starts_with(&ensure_trailing_slash(home_root)) || path == home_root.trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> DirectoryEntry {
        DirectoryEntry {
            name: name.to_string(),
            is_dir: true,
        }
    }

    fn file(name: &str) -> DirectoryEntry {
        DirectoryEntry {
            name: name.to_string(),
            is_dir: false,
        }
    }

    #[test]
    fn breadcrumbs_root_at_home_and_split_segments() {
        assert_eq!(
            build_breadcrumbs("/home/alice/repos/portal/", Some("/home/alice")),
            vec![
                ("/home/alice/".into(), "~".into()),
                ("/home/alice/repos/".into(), "repos".into()),
                ("/home/alice/repos/portal/".into(), "portal".into()),
            ]
        );
        assert_eq!(
            build_breadcrumbs("/home/alice", None),
            vec![("~".into(), "~".into())]
        );
    }

    #[test]
    fn tab_complete_only_completes_unambiguous_directory() {
        assert_eq!(
            tab_complete_dir("/home/alice/re", &[dir("repos"), file("README.md")]),
            Some("/home/alice/repos/".to_string())
        );
        assert_eq!(
            tab_complete_dir("/home/alice/", &[dir("repos"), dir("rust")]),
            None
        );
        assert_eq!(tab_complete_dir("/home/alice/", &[file("README.md")]), None);
    }

    #[test]
    fn home_scoping_and_clamping_enforce_home_boundary() {
        assert_eq!(parent_path("/home/alice/repos/"), "/home/alice/");
        assert_eq!(parent_path("/home"), "/");
        assert_eq!(
            clamp_to_home("/home/".into(), Some("/home/alice")),
            "/home/alice/"
        );
        assert_eq!(
            clamp_to_home("/home/alice/repos/".into(), Some("/home/alice")),
            "/home/alice/repos/"
        );
        assert!(is_path_home_scoped("~/repos", None));
        assert!(!is_path_home_scoped("/etc", Some("/home/alice")));
        assert!(is_path_home_scoped("/home/alice", Some("/home/alice")));
    }

    #[test]
    fn launch_cli_args_order_model_extra_and_permission_flags() {
        let skip = build_launch_cli_args(AgentType::Claude, "sonnet", "--verbose", true, true);
        assert_eq!(
            skip,
            vec![
                "--model",
                "sonnet",
                "--verbose",
                "--dangerously-skip-permissions",
            ]
        );

        let auto = build_launch_cli_args(AgentType::Claude, "", " --debug ", false, true);
        assert_eq!(auto, vec!["--debug", "--permission-mode", "auto"]);
    }
}
