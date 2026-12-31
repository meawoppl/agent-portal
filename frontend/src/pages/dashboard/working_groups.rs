//! Working groups (desktop): the group manager, the worker cards, and
//! the dialog that creates and edits a group.
//!
//! An open group shows its lead's conversation (the lead's ordinary, already
//! mounted `SessionView`) beside a stationary card per worker; see `page.rs`.
//! Cards read only the group record and the attention feed, so a worker's
//! session view is never mounted just to draw its card.

use super::session_order::{host_group_label, session_display_cmp};
use super::types::PortalSession;
use crate::components::{FloatingPane, LaunchDialog, ModelSelect};
use crate::hooks::use_client_websocket;
use crate::portal_client::{use_portal, ConnId};
use crate::utils::{self, On401};
use shared::api::{
    CreateWorkingGroupRequest, GroupLane, LaneAssignment, LaneRole, SessionAttention,
    UpdateWorkingGroupRequest, WorkingGroupInfo, WorkingGroupListResponse,
    DEFAULT_SUMMARIZER_MODEL, MAX_GROUP_LANES,
};
use shared::SessionRole;
use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlInputElement, HtmlSelectElement, HtmlTextAreaElement};
use yew::prelude::*;

pub(super) struct UseWorkingGroups {
    pub groups: Rc<Vec<WorkingGroupInfo>>,
    pub refresh: Callback<()>,
}

#[derive(Default, PartialEq)]
struct Tick(u64);

impl Reducible for Tick {
    type Action = ();
    fn reduce(self: Rc<Self>, (): ()) -> Rc<Self> {
        Rc::new(Self(self.0 + 1))
    }
}

/// The home portal's groups, refetched on `WorkingGroupsChanged`. Fetches
/// nothing while `enabled` is false, so the pane costs nothing when off.
#[hook]
pub(super) fn use_working_groups(enabled: bool) -> UseWorkingGroups {
    let portal = use_portal();
    let groups = use_state_eq(|| Rc::new(Vec::new()));
    let tick = use_reducer(Tick::default);
    let revision = use_client_websocket().working_groups_revision;
    {
        let groups = groups.clone();
        use_effect_with((enabled, revision, tick.0), move |(enabled, _, _)| {
            let cancelled = Rc::new(Cell::new(false));
            if *enabled {
                let cancelled = cancelled.clone();
                spawn_local(async move {
                    let result = portal
                        .fetch_json::<WorkingGroupListResponse>("/api/groups", On401::Logout)
                        .await;
                    if cancelled.get() {
                        return;
                    }
                    if let Ok(list) = result {
                        groups.set(Rc::new(list.groups));
                    }
                });
            } else {
                groups.set(Rc::new(Vec::new()));
            }
            move || cancelled.set(true)
        });
    }
    let refresh = {
        let tick = tick.dispatcher();
        Callback::from(move |()| tick.dispatch(()))
    };
    UseWorkingGroups {
        groups: (*groups).clone(),
        refresh,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum GroupDialog {
    Manage,
    Create,
    Edit(Uuid),
}

#[derive(Properties, PartialEq)]
pub(super) struct GroupManagerProps {
    pub groups: Rc<Vec<WorkingGroupInfo>>,
    pub on_close: Callback<()>,
    pub on_choose: Callback<GroupDialog>,
}

#[function_component(GroupManager)]
pub(super) fn group_manager(props: &GroupManagerProps) -> Html {
    let mut groups: Vec<_> = props.groups.iter().collect();
    groups.sort_by_cached_key(|g| (g.name.to_lowercase(), g.id));
    let on_new = props.on_choose.reform(|_: MouseEvent| GroupDialog::Create);
    html! {
        <FloatingPane overlay_class="launch-dialog-backdrop" pane_class="launch-dialog group-manager" on_close={props.on_close.clone()}>
            <section role="dialog" aria-modal="true" aria-labelledby="group-manager-title">
                <h3 id="group-manager-title">{ "Edit groups" }</h3>
                if groups.is_empty() {
                    <p class="launch-info">{ "No working groups yet." }</p>
                } else {
                    <ul class="group-manager-list">
                        { for groups.into_iter().map(|group| {
                            let id = group.id;
                            let count = group.lanes.len();
                            let onclick = props.on_choose.reform(move |_: MouseEvent| GroupDialog::Edit(id));
                            html! {
                                <li key={id.to_string()}>
                                    <button type="button" {onclick} aria-label={format!("Edit {}", group.name)}>
                                        <span>{ &group.name }</span>
                                        <small>{ if count == 1 { "1 session".into() } else { format!("{count} sessions") } }</small>
                                    </button>
                                </li>
                            }
                        }) }
                    </ul>
                }
                <div class="launch-actions">
                    <button type="button" class="launch-button-cancel" onclick={props.on_close.reform(|_: MouseEvent| ())}>{ "Close" }</button>
                    <button type="button" class="launch-button" onclick={on_new}>{ "New group" }</button>
                </div>
            </section>
        </FloatingPane>
    }
}

#[derive(Properties, PartialEq)]
pub(super) struct WorkerCardsProps {
    pub group: WorkingGroupInfo,
    pub sessions: Vec<PortalSession>,
    pub attention: std::collections::HashMap<crate::portal_client::SessionKey, SessionAttention>,
    pub on_close: Callback<()>,
    /// Opens a worker's full session view.
    pub on_open: Callback<crate::portal_client::SessionKey>,
}

/// Keep worker cards in session display order as their activity changes.
#[function_component(WorkerCards)]
pub(super) fn worker_cards(props: &WorkerCardsProps) -> Html {
    let mut workers: Vec<_> = props
        .group
        .lanes
        .iter()
        .filter(|lane| lane.role == LaneRole::Worker)
        .map(|lane| {
            let key = crate::portal_client::SessionKey::home(lane.session_id);
            (lane, props.sessions.iter().find(|s| s.key == key))
        })
        .collect();
    workers.sort_by(|(a, left), (b, right)| match (left, right) {
        (Some(left), Some(right)) => session_display_cmp(left, right),
        (None, None) => a.session_id.cmp(&b.session_id),
        _ => left.is_none().cmp(&right.is_none()),
    });
    html! {
        <aside class={classes!("group-cards", props.group.lead().is_none().then_some("leadless"))} aria-label="Workers">
            <div class="group-cards-heading">
                <strong>{ &props.group.name }</strong>
                <button type="button" class="header-button" onclick={props.on_close.reform(|_: MouseEvent| ())}>{ "Close group" }</button>
            </div>
            if let Some(goal) = &props.group.goal {
                <p class="group-goal" title={goal.clone()}>{ goal }</p>
            }
            if workers.is_empty() {
                <p class="group-cards-empty">{ "No workers yet. Add sessions from Edit groups." }</p>
            }
            { for workers.into_iter().map(|(lane, session)| {
                let key = crate::portal_client::SessionKey::home(lane.session_id);
                html! {
                    <WorkerCard
                        key={lane.session_id.to_string()}
                        lane={lane.clone()}
                        session={session.cloned()}
                        attention={props.attention.get(&key).cloned()}
                        on_open={{ let on_open = props.on_open.clone(); Callback::from(move |()| on_open.emit(key)) }}
                    />
                }
            }) }
        </aside>
    }
}

#[derive(Properties, PartialEq)]
struct WorkerCardProps {
    lane: GroupLane,
    session: Option<PortalSession>,
    attention: Option<SessionAttention>,
    on_open: Callback<()>,
}

#[function_component(WorkerCard)]
fn worker_card(props: &WorkerCardProps) -> Html {
    let Some(session) = &props.session else {
        return html! {
            <div class="worker-card unavailable">
                <div class="worker-card-summary">{ "This session is no longer available." }</div>
            </div>
        };
    };
    let info = &session.info;
    let (state, state_class) = match &props.attention {
        Some(row) if row.needs_approval => ("Needs approval", "needs-approval"),
        Some(row) if row.working => ("Working", "working"),
        Some(row) if !row.connected => ("Offline", "offline"),
        Some(_) => ("Idle", "idle"),
        None => ("Unknown", "offline"),
    };
    // The summarizer's text is the card body. A status line the agent set
    // itself heads it. With neither, the start of the latest reply stands in.
    let lane = &props.lane;
    let headline = lane.status_line.clone().filter(|_| lane.summary.is_some());
    let (body, updated_at, fallback) = if let Some(summary) = &lane.summary {
        (
            Some(summary.clone()),
            lane.summary_updated_at.clone(),
            false,
        )
    } else if let Some(line) = &lane.status_line {
        (Some(line.clone()), lane.status_updated_at.clone(), false)
    } else {
        let reply = props.attention.as_ref();
        (
            reply
                .map(|row| row.preview.trim().to_string())
                .filter(|preview| !preview.is_empty()),
            reply.and_then(|row| row.reply_at.clone()),
            true,
        )
    };
    let model = info.last_model.clone().unwrap_or_default();
    let onclick = {
        let on_open = props.on_open.clone();
        Callback::from(move |_: MouseEvent| on_open.emit(()))
    };
    html! {
        <button type="button" class="worker-card" {onclick} title="Open this session">
            <div class="worker-card-top">
                <span class="worker-card-name">{ &info.session_name }</span>
                <span class={classes!("worker-card-state", state_class)}>{ state }</span>
            </div>
            <div class="worker-card-meta">
                { info.agent_type.display_name() }
                if !model.is_empty() { { " · " }{ model } }
                { " · " }{ &info.hostname }
            </div>
            if let Some(headline) = headline {
                <div class="worker-card-headline">{ headline }</div>
            }
            <div class={classes!("worker-card-summary", fallback.then_some("fallback"))}>
                { body.unwrap_or_else(|| "No summary yet".to_string()) }
            </div>
            if let Some(at) = updated_at.as_deref().map(relative_time).filter(|t| !t.is_empty()) {
                <div class="worker-card-updated">{ format!("Updated {at}") }</div>
            }
        </button>
    }
}

fn relative_time(at: &str) -> String {
    let Ok(time) = chrono::DateTime::parse_from_rfc3339(at) else {
        return String::new();
    };
    let seconds = ((js_sys::Date::now() / 1000.0) as i64 - time.timestamp()).max(0);
    if seconds < 60 {
        "just now".into()
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86400)
    }
}

#[derive(Properties, PartialEq)]
pub(super) struct GroupEditorProps {
    /// The group being edited; `None` creates one.
    pub group: Option<WorkingGroupInfo>,
    pub groups: Rc<Vec<WorkingGroupInfo>>,
    pub sessions: Vec<PortalSession>,
    pub launcher_refresh: u32,
    pub on_close: Callback<()>,
    /// The saved group's id, or `None` once it is deleted.
    pub on_saved: Callback<Option<Uuid>>,
}

fn assigned_elsewhere(groups: &[WorkingGroupInfo], editing: Option<Uuid>) -> HashSet<Uuid> {
    groups
        .iter()
        .filter(|g| Some(g.id) != editing)
        .flat_map(|g| g.lanes.iter().map(|lane| lane.session_id))
        .collect()
}

#[function_component(GroupEditor)]
pub(super) fn group_editor(props: &GroupEditorProps) -> Html {
    let portal = use_portal();
    let group = props.group.as_ref();
    let group_id = group.map(|g| g.id);
    let name = use_state(|| group.map(|g| g.name.clone()).unwrap_or_default());
    let goal = use_state(|| group.and_then(|g| g.goal.clone()).unwrap_or_default());
    let lead = use_state(|| group.and_then(|g| g.lead()).map(|l| l.session_id));
    let workers = use_state(|| {
        group
            .map(|g| {
                g.lanes
                    .iter()
                    .filter(|l| l.role == LaneRole::Worker)
                    .map(|l| l.session_id)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    let summarize = use_state(|| group.is_none_or(|g| g.summarizer_model.is_some()));
    let summarizer_model = use_state(|| {
        group
            .and_then(|g| g.summarizer_model.clone())
            .unwrap_or_else(|| DEFAULT_SUMMARIZER_MODEL.to_string())
    });
    let brief_lead = use_state(|| true);
    let launching_lead = use_state(|| false);
    let busy = use_state(|| false);
    let confirm_delete = use_state(|| false);
    let error = use_state(|| None::<String>);

    let unavailable = use_memo((props.groups.clone(), group_id), |(groups, editing)| {
        assigned_elsewhere(groups, *editing)
    });
    // A live roster update can assign a selected session while this draft is open.
    {
        let lead = lead.clone();
        let workers = workers.clone();
        use_effect_with(unavailable.clone(), move |taken| {
            if lead.is_some_and(|id| taken.contains(&id)) {
                lead.set(None);
            }
            if workers.iter().any(|id| taken.contains(id)) {
                workers.set(
                    workers
                        .iter()
                        .copied()
                        .filter(|id| !taken.contains(id))
                        .collect(),
                );
            }
        });
    }
    // Use the rail's alphabetical ordering even when the rail groups children
    // or hosts together. Scheduled runs are short-lived and aren't candidates.
    let mut candidates: Vec<&PortalSession> = props
        .sessions
        .iter()
        .filter(|s| {
            s.key.conn == ConnId::HOME
                && s.info.my_role == SessionRole::Owner
                && s.info.scheduled_task_id.is_none()
                && !unavailable.contains(&s.info.id)
        })
        .collect();
    candidates.sort_by(|a, b| session_display_cmp(a, b));
    let session_label =
        |s: &PortalSession| format!("{} ({})", s.info.session_name, host_group_label(s));
    let home_session = |id: Uuid| {
        props
            .sessions
            .iter()
            .find(|s| s.key.conn == ConnId::HOME && s.info.id == id)
    };

    if *launching_lead {
        let on_launched = {
            let (lead, workers, launching_lead) =
                (lead.clone(), workers.clone(), launching_lead.clone());
            Callback::from(move |id: Uuid| {
                workers.set(workers.iter().copied().filter(|w| *w != id).collect());
                lead.set(Some(id));
                launching_lead.set(false);
            })
        };
        let on_close = {
            let launching_lead = launching_lead.clone();
            Callback::from(move |()| launching_lead.set(false))
        };
        return html! {
            <LaunchDialog {on_close} {on_launched} launcher_refresh={props.launcher_refresh} />
        };
    }

    let close = props.on_close.clone();
    let submit = {
        let (name, goal, lead, workers, summarize, summarizer_model, brief_lead, busy, error) = (
            name.clone(),
            goal.clone(),
            lead.clone(),
            workers.clone(),
            summarize.clone(),
            summarizer_model.clone(),
            brief_lead.clone(),
            busy.clone(),
            error.clone(),
        );
        let portal = portal.clone();
        let on_saved = props.on_saved.clone();
        Callback::from(move |e: SubmitEvent| {
            e.prevent_default();
            if *busy {
                return;
            }
            let trimmed = name.trim().to_string();
            if trimmed.is_empty() {
                error.set(Some("Give the group a name.".into()));
                return;
            }
            busy.set(true);
            error.set(None);
            let goal_text = goal.trim().to_string();
            let lanes: Vec<LaneAssignment> = lead
                .iter()
                .map(|id| LaneAssignment {
                    session_id: *id,
                    role: LaneRole::Lead,
                })
                .chain(workers.iter().map(|id| LaneAssignment {
                    session_id: *id,
                    role: LaneRole::Worker,
                }))
                .collect();
            let model = if *summarize {
                summarizer_model.trim().to_string()
            } else {
                String::new()
            };
            let request = match group_id {
                Some(id) => portal.patch(&format!("/api/groups/{id}")),
                None => portal.post("/api/groups"),
            };
            let brief = *brief_lead && lead.is_some();
            let (busy, error, on_saved) = (busy.clone(), error.clone(), on_saved.clone());
            spawn_local(async move {
                let sent = match group_id {
                    Some(_) => {
                        let body = UpdateWorkingGroupRequest {
                            name: Some(trimmed),
                            goal: Some(goal_text),
                            lanes: Some(lanes),
                            summarizer_model: Some(model),
                        };
                        utils::send_json(request, &body).await
                    }
                    None => {
                        let body = CreateWorkingGroupRequest {
                            name: trimmed,
                            goal: (!goal_text.is_empty()).then_some(goal_text),
                            lanes,
                            summarizer_model: (!model.is_empty()).then_some(model),
                            brief_lead: brief,
                        };
                        utils::send_json(request, &body).await
                    }
                };
                let result = async {
                    let response = sent.map_err(|e| e.to_string())?;
                    if !response.ok() {
                        return Err(utils::error_body(response).await);
                    }
                    response
                        .json::<WorkingGroupInfo>()
                        .await
                        .map_err(|e| e.to_string())
                }
                .await;
                busy.set(false);
                match result {
                    Ok(group) => on_saved.emit(Some(group.id)),
                    Err(message) => error.set(Some(message)),
                }
            });
        })
    };

    let delete = group_id.map(|id| {
        let (busy, error) = (busy.clone(), error.clone());
        let confirm_delete = confirm_delete.clone();
        let portal = portal.clone();
        let on_saved = props.on_saved.clone();
        Callback::from(move |_: MouseEvent| {
            if *busy {
                return;
            }
            if !*confirm_delete {
                confirm_delete.set(true);
                return;
            }
            confirm_delete.set(false);
            busy.set(true);
            let request = portal.delete(&format!("/api/groups/{id}"));
            let (busy, error, on_saved) = (busy.clone(), error.clone(), on_saved.clone());
            spawn_local(async move {
                let result = match request.send().await {
                    Ok(response) if response.ok() => Ok(()),
                    Ok(response) => Err(utils::error_body(response).await),
                    Err(e) => Err(e.to_string()),
                };
                busy.set(false);
                match result {
                    Ok(()) => on_saved.emit(None),
                    Err(message) => error.set(Some(message)),
                }
            });
        })
    });

    let on_lead_select = {
        let (lead, workers) = (lead.clone(), workers.clone());
        Callback::from(move |e: Event| {
            let value = e.target_unchecked_into::<HtmlSelectElement>().value();
            let id = Uuid::parse_str(&value).ok();
            if let Some(id) = id {
                workers.set(workers.iter().copied().filter(|w| *w != id).collect());
            }
            lead.set(id);
        })
    };
    let lane_count = workers.len() + usize::from(lead.is_some());
    let full = lane_count >= MAX_GROUP_LANES;
    let new_lead_fits = lead.is_some() || !full;
    // A freshly launched lead is not in the session list until its next poll.
    let lead_listed = lead.is_none_or(|id| candidates.iter().any(|s| s.info.id == id));

    html! {
        <FloatingPane overlay_class="launch-dialog-backdrop" pane_class="launch-dialog group-editor" on_close={props.on_close.clone()}>
            <form onsubmit={submit} aria-label={if group_id.is_some() { "Edit working group" } else { "New working group" }}>
                <h3>{ if group_id.is_some() { "Edit working group" } else { "New working group" } }</h3>
                <p class="launch-info">
                    { "The lead is your conversation; it tasks the workers, which show as cards. A session belongs to one group at a time." }
                </p>
                <div class="launch-field">
                    <label for="group-name">{ "Name" }</label>
                    <input id="group-name" value={(*name).clone()} disabled={*busy}
                        oninput={{ let name = name.clone(); Callback::from(move |e: InputEvent| name.set(e.target_unchecked_into::<HtmlInputElement>().value())) }} />
                </div>
                <div class="launch-field">
                    <label for="group-goal">{ "Goal" }</label>
                    <textarea id="group-goal" rows="3" value={(*goal).clone()} disabled={*busy}
                        placeholder="What should this group get done?"
                        oninput={{ let goal = goal.clone(); Callback::from(move |e: InputEvent| goal.set(e.target_unchecked_into::<HtmlTextAreaElement>().value())) }} />
                </div>
                <div class="launch-field">
                    <label for="group-lead">{ "Lead" }</label>
                    <div class="group-editor-lead-row">
                        <select id="group-lead" disabled={*busy} onchange={on_lead_select}>
                            <option value="" selected={lead.is_none()}>{ "No lead" }</option>
                            if !lead_listed {
                                if let Some(id) = *lead {
                                    <option value={id.to_string()} selected=true disabled=true>{ home_session(id).map(session_label).unwrap_or_else(|| {
                                        if group.is_some_and(|g| g.lanes.iter().any(|l| l.session_id == id)) {
                                            format!("Unavailable lead ({id})")
                                        } else { "New session (starting)".into() }
                                    }) }</option>
                                }
                            }
                            { for candidates.iter().map(|s| html! {
                                <option value={s.info.id.to_string()} selected={*lead == Some(s.info.id)}
                                    disabled={!new_lead_fits && !workers.contains(&s.info.id)}>
                                    { session_label(s) }
                                </option>
                            }) }
                        </select>
                        <button type="button" class="launch-button-cancel" disabled={*busy || !new_lead_fits}
                            title={(!new_lead_fits).then_some("Remove a worker to make room for a new lead")}
                            onclick={{ let launching_lead = launching_lead.clone(); Callback::from(move |_| launching_lead.set(true)) }}>
                            { "Launch new lead…" }
                        </button>
                    </div>
                    if group_id.is_none() && lead.is_some() {
                        <label class="group-editor-check">
                            <input type="checkbox" checked={*brief_lead} disabled={*busy}
                                onchange={{ let brief_lead = brief_lead.clone(); Callback::from(move |e: Event| brief_lead.set(e.target_unchecked_into::<HtmlInputElement>().checked())) }} />
                            { "Ask the lead to start work on the group goal" }
                        </label>
                    }
                </div>
                <div class="launch-field">
                    <span class="group-editor-label">{ format!("Workers ({} of {})", workers.len(), MAX_GROUP_LANES - usize::from(lead.is_some())) }</span>
                    <ul class="group-editor-sessions">
                        { for candidates.iter().filter(|s| *lead != Some(s.info.id)).map(|session| {
                            let id = session.info.id;
                            let checked = workers.contains(&id);
                            let on_toggle = {
                                let workers = workers.clone();
                                Callback::from(move |_: Event| {
                                    let mut next = (*workers).clone();
                                    if let Some(at) = next.iter().position(|w| *w == id) {
                                        next.remove(at);
                                    } else {
                                        next.push(id);
                                    }
                                    workers.set(next);
                                })
                            };
                            let checkbox_id = format!("group-member-{id}");
                            html! {
                                <li key={id.to_string()} class="group-editor-session">
                                    <input type="checkbox" id={checkbox_id.clone()} {checked}
                                        disabled={*busy || (!checked && full)} onchange={on_toggle} />
                                    <label for={checkbox_id}>
                                        <span class="group-editor-session-name">{ &session.info.session_name }</span>
                                        <span class="group-editor-session-host">{ host_group_label(session) }</span>
                                    </label>
                                </li>
                            }
                        }) }
                    </ul>
                    // Members can outlive their entry in the active-session picker.
                    { for workers.iter().copied().filter(|id| !candidates.iter().any(|s| s.info.id == *id)).map(|id| {
                        let workers = workers.clone();
                        let label = home_session(id).map(session_label).unwrap_or_else(|| id.to_string());
                        html! {
                            <button type="button" class="launch-button-cancel" disabled={*busy}
                                onclick={Callback::from(move |_| workers.set(workers.iter().copied().filter(|w| *w != id).collect()))}>
                                { format!("Remove unavailable worker {label}") }
                            </button>
                        }
                    }) }
                </div>
                <div class="launch-field">
                    <label class="group-editor-check">
                        <input type="checkbox" checked={*summarize} disabled={*busy}
                            onchange={{ let summarize = summarize.clone(); Callback::from(move |e: Event| summarize.set(e.target_unchecked_into::<HtmlInputElement>().checked())) }} />
                        { "Summarize worker cards" }
                    </label>
                    if *summarize {
                        <label for="group-summarizer">{ "Summarizer model" }</label>
                        <ModelSelect id="group-summarizer" agent_type={shared::AgentType::Claude}
                            value={(*summarizer_model).clone()} required=true disabled={*busy}
                            on_change={{ let model = summarizer_model.clone(); Callback::from(move |value| model.set(value)) }} />
                        <p class="setting-description">{ "Runs on each worker's own machine, using that machine's agent login." }</p>
                    }
                </div>
                if let Some(message) = &*error { <p class="launch-error" role="alert">{ message }</p> }
                <div class="launch-actions">
                    if let Some(delete) = delete {
                        <button type="button" class={classes!("launch-button-cancel", "group-editor-delete", confirm_delete.then_some("confirming"))} disabled={*busy} onclick={delete}>
                            { if *confirm_delete { "Click again to confirm" } else { "Delete group" } }
                        </button>
                    }
                    <button type="button" class="launch-button-cancel" disabled={*busy} onclick={Callback::from(move |_| close.emit(()))}>{ "Cancel" }</button>
                    <button type="submit" class="launch-button" disabled={*busy}>{ if *busy { "Saving…" } else { "Save" } }</button>
                </div>
            </form>
        </FloatingPane>
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;

    #[test]
    fn other_groups_reserve_both_leads_and_workers() {
        let roster = || WorkingGroupInfo {
            id: Uuid::new_v4(),
            name: "group".into(),
            goal: None,
            summarizer_model: None,
            lanes: [LaneRole::Lead, LaneRole::Worker]
                .into_iter()
                .map(|role| GroupLane {
                    session_id: Uuid::new_v4(),
                    role,
                    status_line: None,
                    status_updated_at: None,
                    summary: None,
                    summary_updated_at: None,
                })
                .collect(),
        };
        let groups = [roster(), roster()];
        let taken = assigned_elsewhere(&groups, Some(groups[0].id));
        for lane in &groups[0].lanes {
            assert!(!taken.contains(&lane.session_id));
        }
        for lane in &groups[1].lanes {
            assert!(taken.contains(&lane.session_id));
        }
        let new_group = assigned_elsewhere(&groups, None);
        assert_eq!(new_group.len(), 4);
        assert!(!new_group.contains(&Uuid::new_v4()));
    }
}
