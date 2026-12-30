use crate::components::plugin_discovery::{
    fetch_launcher_plugins, plugin_overrides, PluginSuggestionStrip,
};
use crate::components::skip_permissions::{
    auto_mode_args, skip_permissions_args, skip_permissions_label, AUTO_MODE_LABEL,
};
use crate::components::{DismissibleBackdrop, ModelSelect, ProxyTokenSetup};
use crate::hooks::{use_escape_capture, use_focus_trap};
use crate::utils;
use shared::api::{DashboardRequest, DashboardResponse, LaunchRequest};
use shared::{AgentInstall, LauncherInfo};
use std::collections::BTreeMap;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;
use yew::prelude::*;

use super::launch_target_picker::{
    build_breadcrumbs, build_launch_cli_args, first_launchable, is_path_home_scoped,
    load_last_launch_dir_for, load_last_launcher, probe_agents_for, render_dir_listing,
    save_last_launch_dir_for, save_last_launcher, selected_shared, unavailable_reason,
    use_dir_browser, use_dir_browser_controls, AgentTargetSelect, DirBrowserCallbacks,
    DirectoryTargetSelect, LauncherTargetSelect, CONNECT_NEW, SHARED_AGENTS, SHARED_WORKSPACE,
};
use shared::api::shared_hosts::SharedHostInfo;

fn args_placeholder(agent_type: shared::AgentType) -> &'static str {
    match agent_type {
        shared::AgentType::Claude => "ex: --model sonnet --allowedTools \"Bash Edit\"",
        shared::AgentType::Codex => "ex: -c model=gpt-5.5 -c model_reasoning_effort=high",
        shared::AgentType::Muse => "ex: --reasoning-effort high --preset native-basic",
        shared::AgentType::Antigravity => "ex: --model gemini-3.8-flash",
    }
}

#[derive(Properties, PartialEq)]
pub struct LaunchDialogProps {
    pub on_close: Callback<()>,
    pub on_launched: Callback<Uuid>,
    /// Ticks on `ServerToClient::LaunchersChanged` (#710): the dialog
    /// refetches its launcher list live, so a launcher coming online while
    /// the dialog is open appears without reopening it.
    #[prop_or(0)]
    pub launcher_refresh: u32,
}

#[function_component(LaunchDialog)]
pub fn launch_dialog(props: &LaunchDialogProps) -> Html {
    let launchers = use_state(Vec::<LauncherInfo>::new);
    // Shared computers the caller can launch on now. A selected one is not a
    // launcher: it has no directory listing, agent probe or plugin scan, and
    // every session runs in its workspace without extra CLI arguments.
    let shared_hosts = use_state(Vec::<SharedHostInfo>::new);
    let selected_launcher = use_state(|| None::<Uuid>);
    // When true the dialog shows ProxyTokenSetup instead of the launch form.
    // Auto-set to true when no launchers are connected; set by the dropdown sentinel.
    let show_install = use_state(|| false);
    let importing = use_state(|| false);
    // Default to `~`; the remembered directory is per-launcher (#1326) and
    // can only be resolved once a launcher is chosen, so the mount effect
    // seeds the real path via `fetch_initial` after selecting the machine.
    let dir = use_dir_browser();
    let extra_args = use_state(String::new);
    // Optional human-chosen session name. Drives the dashboard/nav label and,
    // when a worktree is created, the worktree branch name.
    let session_name = use_state(String::new);
    let agent_type = use_state(|| shared::AgentType::Claude);
    // The agent for a shared computer, kept apart from the personal draft so
    // switching machines restores each one's choice.
    let shared_agent = use_state(|| shared::AgentType::Claude);
    // The machine the directory browser's state belongs to: returning to it
    // from a shared computer keeps the path being edited.
    let dir_owner = use_state(|| None::<Uuid>);
    // Model selector value — the CLI model argument, or "" for the agent's
    // own default. Reset on agent switch since the catalogs don't overlap.
    let model_arg = use_state(String::new);
    let skip_permissions = use_state(|| false);
    // Claude auto mode. Mutually exclusive with skip-permissions: checking
    // one clears the other, since bypassing permissions would override it.
    let auto_mode = use_state(|| false);
    // Opt-in git worktree: when checked, the launcher creates a worktree from
    // the repo containing the chosen directory and runs the session there.
    let create_worktree = use_state(|| false);
    let launching = use_state(|| false);
    let error_msg = use_state(|| None::<String>);
    let agent_installs = use_state(Vec::<AgentInstall>::new);
    let probing_agents = use_state(|| false);
    let plugin_suggestions = use_state(Vec::<shared::api::PortalPluginInfo>::new);
    let plugin_suggestion_error = use_state(|| None::<String>);
    // Plugins switched on or off here, keyed by name; cleared with the target.
    let plugin_choices = use_state(BTreeMap::<String, bool>::new);
    // The launcher and directory the suggestions (and so the choices) were
    // loaded for. A launch only sends choices made for its own target, even
    // in the render before the effect above clears them.
    let plugin_target = use_state(|| None::<(Option<Uuid>, String)>);

    // Fetch launchers on mount and on every LaunchersChanged tick (#710);
    // auto-select install mode when none are connected.
    {
        let launchers = launchers.clone();
        let shared_hosts = shared_hosts.clone();
        let dir_owner = dir_owner.clone();
        let selected_launcher = selected_launcher.clone();
        let show_install = show_install.clone();
        let dir = dir.clone();
        let agent_installs = agent_installs.clone();
        let probing_agents = probing_agents.clone();
        use_effect_with(props.launcher_refresh, move |_| {
            spawn_local(async move {
                if let Ok(data) = utils::fetch_launchers().await {
                    // A Portal without shared computers, or one whose control
                    // plane is unreachable, still offers personal launchers.
                    // Computers that can't take a session now are still listed,
                    // with the reason, but are never picked automatically.
                    let shared = crate::shared_hosts_api::list().await.unwrap_or_default();
                    let known = |id: Uuid| {
                        data.iter().any(|l| l.launcher_id == id)
                            || shared.iter().any(|h| h.id == id)
                    };
                    let launchable = |id: Uuid| {
                        data.iter().any(|l| l.launcher_id == id)
                            || shared.iter().any(|h| h.id == id && h.can_launch)
                    };
                    // A live refresh must not yank a selection that is
                    // still valid — but a selection whose launcher just
                    // dropped off the list is stale, and launching against
                    // it would send a dead launcher_id (codex review on
                    // this PR). Re-steer whenever the current selection
                    // isn't in the fresh list.
                    let selection_valid = selected_launcher.is_some_and(known);
                    if !selection_valid {
                        // Prefer the last-used machine if it is still
                        // available (#1326); otherwise fall back to the first
                        // personal launcher, then the first shared computer
                        // that can take a session. With only unavailable
                        // shared computers, select one so its reason shows
                        // rather than the connect-a-host panel.
                        let chosen = load_last_launcher()
                            .filter(|id| launchable(*id))
                            .or_else(|| data.first().map(|l| l.launcher_id))
                            .or_else(|| first_launchable(&shared))
                            .or_else(|| shared.first().map(|h| h.id));
                        if let Some(lid) = chosen {
                            selected_launcher.set(Some(lid));
                            if selected_shared(&shared, Some(lid)).is_none() {
                                dir_owner.set(Some(lid));
                                dir.fetch_initial(lid, load_last_launch_dir_for(lid));
                                probe_agents_for(
                                    lid,
                                    agent_installs.clone(),
                                    probing_agents.clone(),
                                );
                            }
                            show_install.set(false);
                        } else {
                            selected_launcher.set(None);
                            show_install.set(true);
                        }
                    }
                    launchers.set(data);
                    shared_hosts.set(shared);
                }
            });
            || ()
        });
    }

    let on_shared = selected_shared(&shared_hosts, *selected_launcher).is_some();
    // A shared computer the latest list reports as unable to take a session
    // can't be launched on; the picker says why. A block the list hasn't
    // caught up with is still refused by the server, keeping the draft.
    let shared_blocked = selected_shared(&shared_hosts, *selected_launcher)
        .and_then(unavailable_reason)
        .is_some();
    {
        let target = (*selected_launcher, (*dir.path).clone(), on_shared);
        let plugin_suggestions = plugin_suggestions.clone();
        let plugin_suggestion_error = plugin_suggestion_error.clone();
        let plugin_choices = plugin_choices.clone();
        let plugin_target = plugin_target.clone();
        use_effect_with(target, move |(launcher, path, on_shared)| {
            let (launcher, path) = ((!*on_shared).then_some(*launcher).flatten(), path.clone());
            // Suggestions for a directory the user has already moved past must
            // not overwrite the current ones.
            let current = std::rc::Rc::new(std::cell::Cell::new(true));
            plugin_suggestions.set(Vec::new());
            plugin_suggestion_error.set(None);
            plugin_choices.set(BTreeMap::new());
            plugin_target.set(None);
            if let Some(launcher) = launcher {
                let current = current.clone();
                spawn_local(async move {
                    let result = fetch_launcher_plugins(launcher, Some(path.clone())).await;
                    if !current.get() {
                        return;
                    }
                    match result {
                        Ok(data) => {
                            plugin_suggestions.set(data.plugins);
                            plugin_target.set(Some((Some(launcher), path)));
                        }
                        Err(err) => plugin_suggestion_error
                            .set(Some(format!("Could not load plugin suggestions: {err}"))),
                    }
                });
            }
            move || current.set(false)
        });
    }

    let DirBrowserCallbacks {
        on_path_input,
        on_path_keydown,
        on_navigate: navigate_to,
    } = use_dir_browser_controls(&dir, selected_launcher.clone());

    let on_args_input = {
        let extra_args = extra_args.clone();
        Callback::from(move |e: InputEvent| {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                extra_args.set(input.value());
            }
        })
    };

    let on_session_name_input = {
        let session_name = session_name.clone();
        Callback::from(move |e: InputEvent| {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                session_name.set(input.value());
            }
        })
    };

    let on_agent_type_change = {
        let agent_type = agent_type.clone();
        let model_arg = model_arg.clone();
        Callback::from(move |e: Event| {
            if let Some(select) = e.target_dyn_into::<web_sys::HtmlSelectElement>() {
                let val = select.value();
                agent_type.set(match val.as_str() {
                    "codex" => shared::AgentType::Codex,
                    "muse" => shared::AgentType::Muse,
                    "antigravity" => shared::AgentType::Antigravity,
                    _ => shared::AgentType::Claude,
                });
                model_arg.set(String::new());
            }
        })
    };

    let on_shared_agent_change = {
        let shared_agent = shared_agent.clone();
        Callback::from(move |e: Event| {
            if let Some(select) = e.target_dyn_into::<web_sys::HtmlSelectElement>() {
                shared_agent.set(match select.value().as_str() {
                    "codex" => shared::AgentType::Codex,
                    _ => shared::AgentType::Claude,
                });
            }
        })
    };

    let on_model_change = {
        let model_arg = model_arg.clone();
        Callback::from(move |value: String| model_arg.set(value))
    };

    let on_skip_permissions = {
        let skip_permissions = skip_permissions.clone();
        let auto_mode = auto_mode.clone();
        Callback::from(move |e: Event| {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                skip_permissions.set(input.checked());
                if input.checked() {
                    auto_mode.set(false);
                }
            }
        })
    };

    let on_auto_mode = {
        let auto_mode = auto_mode.clone();
        let skip_permissions = skip_permissions.clone();
        Callback::from(move |e: Event| {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                auto_mode.set(input.checked());
                if input.checked() {
                    skip_permissions.set(false);
                }
            }
        })
    };

    let on_create_worktree = {
        let create_worktree = create_worktree.clone();
        Callback::from(move |e: Event| {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                create_worktree.set(input.checked());
            }
        })
    };

    // Enter toggles a focused checkbox (#1384). Checkboxes natively toggle on
    // Space only; wiring Enter to synthesize a click keeps the dialog's "Enter
    // activates the focused control" model consistent (the change event then
    // flows through the checkbox's own `onchange`). Space still works natively.
    let on_checkbox_enter = Callback::from(move |e: KeyboardEvent| {
        if e.key() == "Enter" {
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                e.prevent_default();
                input.click();
            }
        }
    });

    let on_launcher_change = {
        let selected_launcher = selected_launcher.clone();
        let show_install = show_install.clone();
        let dir = dir.clone();
        let agent_installs = agent_installs.clone();
        let probing_agents = probing_agents.clone();
        let shared_hosts = shared_hosts.clone();
        let importing = importing.clone();
        let dir_owner = dir_owner.clone();
        Callback::from(move |e: Event| {
            if let Some(select) = e.target_dyn_into::<web_sys::HtmlSelectElement>() {
                if select.value() == CONNECT_NEW {
                    show_install.set(true);
                    selected_launcher.set(None);
                } else if let Ok(id) = select.value().parse::<Uuid>() {
                    show_install.set(false);
                    selected_launcher.set(Some(id));
                    if selected_shared(&shared_hosts, Some(id)).is_some() {
                        // Nothing to browse; importing is a launcher feature.
                        importing.set(false);
                        return;
                    }
                    // Switching to another machine re-establishes its
                    // home_root and restores that machine's remembered
                    // directory (#1326). Returning from a shared computer to
                    // the machine already browsed keeps the path in progress.
                    if *dir_owner != Some(id) {
                        dir_owner.set(Some(id));
                        dir.fetch_initial(id, load_last_launch_dir_for(id));
                    }
                    probe_agents_for(id, agent_installs.clone(), probing_agents.clone());
                }
            }
        })
    };

    // Primary action, invoked by the Launch button and by Enter from any
    // non-button field (#1384). `Callback<()>` so both call sites can fire it.
    let launch: Callback<()> = {
        let launch_target = (*selected_launcher, (*dir.path).clone());
        let plugin_selection = (plugin_target.as_ref() == Some(&launch_target) && !on_shared)
            .then(|| plugin_overrides(&plugin_suggestions, &plugin_choices))
            .flatten();
        let shared_agent = shared_agent.clone();
        let dir_path = dir.path.clone();
        let home_root = dir.home_root.clone();
        let extra_args = extra_args.clone();
        let session_name = session_name.clone();
        let agent_type = agent_type.clone();
        let model_arg = model_arg.clone();
        let skip_permissions = skip_permissions.clone();
        let auto_mode = auto_mode.clone();
        let create_worktree = create_worktree.clone();
        let selected_launcher = selected_launcher.clone();
        let launching = launching.clone();
        let error_msg = error_msg.clone();
        let on_close = props.on_close.clone();
        let on_launched = props.on_launched.clone();
        Callback::from(move |_: ()| {
            if shared_blocked {
                return;
            }
            // A shared computer takes its managed defaults: the fixed
            // workspace and no CLI arguments. The personal draft stays as it
            // was, for switching back.
            let (working_dir, claude_args, selected_agent_type, want_worktree) = if on_shared {
                (
                    SHARED_WORKSPACE.to_owned(),
                    Vec::new(),
                    *shared_agent,
                    false,
                )
            } else {
                let working_dir = (*dir_path).clone();
                if working_dir.is_empty() {
                    error_msg.set(Some("Working directory is required".to_string()));
                    return;
                }
                if !is_path_home_scoped(&working_dir, (*home_root).as_deref()) {
                    error_msg.set(Some(
                        "Choose a directory under the launcher's home folder".to_string(),
                    ));
                    return;
                }
                let claude_args = build_launch_cli_args(
                    *agent_type,
                    &model_arg,
                    &extra_args,
                    *skip_permissions,
                    *auto_mode,
                );
                (working_dir, claude_args, *agent_type, *create_worktree)
            };

            let launcher_id = *selected_launcher;
            let name = utils::owned_non_blank(&session_name);
            let launching = launching.clone();
            let error_msg = error_msg.clone();
            let on_close = on_close.clone();
            let on_launched = on_launched.clone();
            let plugin_selection = plugin_selection.clone();

            launching.set(true);
            error_msg.set(None);

            spawn_local(async move {
                let body = LaunchRequest {
                    launch: shared::LaunchSpec {
                        working_directory: working_dir.clone(),
                        session_name: name.clone(),
                        claude_args,
                        agent_type: selected_agent_type,
                        worktree: if want_worktree {
                            shared::WorktreeMode::Repo { branch: None }
                        } else {
                            shared::WorktreeMode::None
                        },
                    },
                    launcher_id,
                    name,
                    create_worktree: false,
                    plugin_selection,
                };

                match crate::dashboard_rpc::request(DashboardRequest::Launch(body)).await {
                    Ok(DashboardResponse::Launched(launched)) => {
                        // Remember which machine we launched on, and where on
                        // that machine, so reopening the dialog defaults back to
                        // this launcher + directory next time (#1326).
                        if let Some(lid) = launcher_id {
                            save_last_launcher(lid);
                            if !on_shared {
                                save_last_launch_dir_for(lid, &working_dir);
                            }
                        }
                        on_launched.emit(launched.session_id);
                        on_close.emit(());
                    }
                    Ok(_) => error_msg.set(Some("Unexpected launch reply".into())),
                    Err(e) => error_msg.set(Some(format!("Error {}: {}", e.status, e.message))),
                }
                launching.set(false);
            });
        })
    };

    // Keyboard access (#1384): trap Tab within the dialog and focus its first
    // field on open. Escape closes it (capture-phase so it doesn't reach the
    // bubble-phase nav/interrupt handlers underneath).
    //
    // Enter activates only the *focused* control (native button/link behavior),
    // never a dialog-wide submit: opening focus lands on the launcher <select>
    // (a no-op for Enter), so a stray Enter can't launch a half-configured
    // session. To launch you Tab to the Launch button and press Enter/Space.
    let dialog_ref = use_node_ref();
    use_focus_trap(dialog_ref.clone());
    use_escape_capture(true, props.on_close.clone());

    let breadcrumbs = build_breadcrumbs(&dir.path, (*dir.home_root).as_deref());
    let dir_listing_html = render_dir_listing(&dir, &navigate_to, "Empty directory", false);

    let launcher_select_html = html! {
        <LauncherTargetSelect
            launchers={(*launchers).clone()}
            shared_hosts={(*shared_hosts).clone()}
            selected={*selected_launcher}
            on_change={on_launcher_change}
            include_connect_new={true}
            connect_new_selected={*show_install}
        />
    };

    html! {
        <DismissibleBackdrop class="launch-dialog-backdrop" on_close={props.on_close.clone()}>
            <div
                ref={dialog_ref}
                class="launch-dialog launch-session-dialog" role="dialog" aria-modal="true" aria-labelledby="launch-session-title"
            >
                <h3 id="launch-session-title">{ "Launch Session" }</h3>
                <div class="launch-session-body">
                    { launcher_select_html }

                    if !*show_install && !on_shared {
                        <div class="launch-source-tabs" role="group" aria-label="Session source">
                            <button type="button" class="launch-button-cancel" aria-pressed={(!*importing).to_string()} onclick={let importing = importing.clone(); Callback::from(move |_| importing.set(false))}>{"New session"}</button>
                            <button type="button" class="launch-button-cancel" aria-pressed={importing.to_string()} onclick={let importing = importing.clone(); Callback::from(move |_| importing.set(true))}>{"Import existing"}</button>
                        </div>
                    }

                    if *show_install {
                        // Install mode: show setup instructions
                        <ProxyTokenSetup />
                    } else if *importing {
                        if let Some(launcher_id) = *selected_launcher {
                            <super::session_import::SessionImport
                                key={launcher_id.to_string()}
                                {launcher_id}
                                supported={launchers.iter().find(|l| l.launcher_id == launcher_id).is_some_and(|l| l.capabilities.iter().any(|c| c == shared::LAUNCHER_CAPABILITY_IMPORT_CODEX))}
                                on_open={let opened = props.on_launched.clone(); let close = props.on_close.clone(); Callback::from(move |id| { opened.emit(id); close.emit(()); })}
                            />
                        }
                    } else if on_shared {
                        // A shared computer runs its managed defaults; only the
                        // agent and the session name are the launcher's choice.
                        <AgentTargetSelect
                            selected={*shared_agent}
                            installs={Vec::new()}
                            probing={false}
                            agents={&SHARED_AGENTS[..]}
                            on_change={on_shared_agent_change}
                        />
                        <div class="launch-note shared-launch-note">
                            { format!(
                                "Runs in {SHARED_WORKSPACE} with this computer's managed defaults: \
                                 the agent's default model and permissions, no extra CLI arguments."
                            ) }
                        </div>
                        <div class="launch-field">
                            <label>{ "Session name (optional)" }</label>
                            <input
                                type="text"
                                placeholder="defaults to workspace"
                                value={(*session_name).clone()}
                                oninput={on_session_name_input.clone()}
                            />
                        </div>
                    } else {
                        // Launch mode: agent selector, directory browser, args, actions
                        <div class="launch-session-pickers">
                            <div>
                                <AgentTargetSelect
                                    selected={*agent_type}
                                    installs={(*agent_installs).clone()}
                                    probing={*probing_agents}
                                    on_change={on_agent_type_change}
                                />
                            </div>
                            // Model picker — catalogs from the claude-codes /
                            // codex-codes crates; "" means the agent's own default.
                            <div class="launch-field">
                                <label>{ "Model" }</label>
                                <ModelSelect
                                    agent_type={*agent_type}
                                    value={(*model_arg).clone()}
                                    on_change={on_model_change}
                                />
                            </div>
                        </div>
                        // Directory browser
                        <DirectoryTargetSelect
                            path={(*dir.path).clone()}
                            collapsible_browser=true
                            {breadcrumbs}
                            listing={dir_listing_html}
                            on_path_input={on_path_input}
                            on_path_keydown={on_path_keydown.clone()}
                            on_navigate={navigate_to.clone()}
                        />

                        if let Some(err) = dir.error.as_ref() {
                            <div class="dir-error-msg" role="alert">{ err }</div>
                        }

                        <PluginSuggestionStrip
                            plugins={(*plugin_suggestions).clone()}
                            error={(*plugin_suggestion_error).clone()}
                            choices={(*plugin_choices).clone()}
                            on_toggle={{
                                let plugin_choices = plugin_choices.clone();
                                Callback::from(move |(name, enabled): (String, bool)| {
                                    let mut choices = (*plugin_choices).clone();
                                    choices.insert(name, enabled);
                                    plugin_choices.set(choices);
                                })
                            }}
                        />

                        <details class="launch-disclosure launch-session-options">
                            <summary>{"Session name, worktree and CLI arguments"}</summary>
                            // Session name — shown in the dashboard/nav. Also names the
                            // worktree branch when one is created.
                            <div class="launch-field">
                                <label>{ "Session name (optional)" }</label>
                                <input
                                    type="text"
                                    placeholder="defaults to the folder name"
                                    value={(*session_name).clone()}
                                    oninput={on_session_name_input}
                                />
                            </div>

                            // Extra CLI arguments
                            <div class="launch-field">
                                <label>{ "Extra CLI Arguments (optional)" }</label>
                                <input
                                    type="text"
                                    placeholder={args_placeholder(*agent_type)}
                                    value={(*extra_args).clone()}
                                    oninput={on_args_input}
                                />
                            </div>

                            // Git worktree: create an isolated worktree for this session
                            // when the chosen directory lives in a git repository.
                            <div class="launch-field launch-checkbox">
                                <label>
                                    <input
                                        type="checkbox"
                                        checked={*create_worktree}
                                        onchange={on_create_worktree.clone()}
                                        onkeydown={on_checkbox_enter.clone()}
                                    />
                                    { " Create git worktree (requires a git repo)" }
                                </label>
                            </div>

                            if *create_worktree {
                                <div class="launch-note">
                                    {
                                        if !utils::is_non_blank(&session_name) {
                                            "Worktree branch will be named session-<timestamp> (set a session name above to name it)".to_string()
                                        } else {
                                            format!("Worktree branch will be named {}", session_name.trim())
                                        }
                                    }
                                </div>
                            }

                        </details>
                        // Auto mode (Claude only): the classifier approves routine
                        // tool calls; the rest still surface as permission cards.
                        if auto_mode_args(*agent_type).is_some() {
                            <div class="launch-field launch-checkbox">
                                <label>
                                    <input
                                        type="checkbox"
                                        checked={*auto_mode}
                                        onchange={on_auto_mode.clone()}
                                        onkeydown={on_checkbox_enter.clone()}
                                    />
                                    { format!(" {AUTO_MODE_LABEL}") }
                                </label>
                            </div>
                        }

                        if !skip_permissions_args(*agent_type).is_empty() {
                            // Permission bypass checkbox (agent-specific)
                            <div class="launch-field launch-checkbox">
                                <label>
                                    <input
                                        type="checkbox"
                                        checked={*skip_permissions}
                                        onchange={on_skip_permissions.clone()}
                                        onkeydown={on_checkbox_enter.clone()}
                                    />
                                    { format!(" {}", skip_permissions_label(*agent_type)) }
                                </label>
                            </div>
                        }

                    }
                </div>
                if !*show_install && !*importing {
                    if let Some(ref err) = *error_msg {
                        <p class="launch-error" role="alert">{ err }</p>
                    }
                }
                <div class="launch-actions">
                    <button
                        type="button"
                        class="launch-button-cancel"
                        onclick={
                            let on_close = props.on_close.clone();
                            Callback::from(move |_| on_close.emit(()))
                        }
                    >
                        { if *show_install || *importing { "Close" } else { "Cancel" } }
                    </button>
                    if !*show_install && !*importing {
                        <button
                            type="button"
                            class="launch-button"
                            onclick={
                                let launch = launch.clone();
                                Callback::from(move |_: MouseEvent| launch.emit(()))
                            }
                            disabled={*launching || shared_blocked}
                        >
                            { if *launching { "Launching..." } else { "Launch" } }
                        </button>
                    }
                </div>
            </div>
        </DismissibleBackdrop>
    }
}
