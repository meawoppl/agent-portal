//! Working groups (opt-in, desktop): the group strip above the session views
//! and the dialog that creates and edits a group.
//!
//! Group mode itself adds no views. The dashboard already keeps one
//! `SessionView` mounted per activated session; opening a group shows its
//! members' wrappers side by side as lanes (see `page.rs`), so a lane is the
//! full session view with its live transcript and input bar, and leaving the
//! group never remounts anything.

use super::types::PortalSession;
use crate::components::FloatingPane;
use crate::hooks::use_client_websocket;
use crate::portal_client::use_portal;
use crate::utils::{self, On401};
use shared::api::{
    CreateWorkingGroupRequest, GroupLane, LaneAssignment, LaneRole, UpdateWorkingGroupRequest,
    WorkingGroupInfo, WorkingGroupListResponse, MAX_GROUP_LANES,
};
use shared::SessionRole;
use std::cell::Cell;
use std::rc::Rc;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlInputElement, HtmlTextAreaElement};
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

#[derive(Properties, PartialEq)]
pub(super) struct GroupStripProps {
    pub groups: Rc<Vec<WorkingGroupInfo>>,
    pub open: Option<Uuid>,
    /// `None` returns to the normal single-session view.
    pub on_open: Callback<Option<Uuid>>,
    pub on_new: Callback<()>,
    pub on_edit: Callback<Uuid>,
}

#[function_component(GroupStrip)]
pub(super) fn group_strip(props: &GroupStripProps) -> Html {
    html! {
        <nav class="group-strip" aria-label="Working groups">
            <span class="group-strip-label">{ "Groups" }</span>
            { for props.groups.iter().map(|group| {
                let active = props.open == Some(group.id);
                let id = group.id;
                let on_open = props.on_open.clone();
                let onclick = Callback::from(move |_: MouseEvent| {
                    on_open.emit(if active { None } else { Some(id) });
                });
                html! {
                    <button
                        key={group.id.to_string()}
                        type="button"
                        class={classes!("group-chip", active.then_some("active"))}
                        aria-pressed={active.to_string()}
                        title={group.goal.clone().unwrap_or_default()}
                        {onclick}
                    >
                        <span class="group-chip-name">{ &group.name }</span>
                        <span class="group-chip-count">{ group.lanes.len() }</span>
                    </button>
                }
            }) }
            if let Some(id) = props.open {
                <button
                    type="button"
                    class="group-strip-action"
                    onclick={{ let on_edit = props.on_edit.clone(); Callback::from(move |_| on_edit.emit(id)) }}
                >
                    { "Edit" }
                </button>
                <button
                    type="button"
                    class="group-strip-action"
                    onclick={{ let on_open = props.on_open.clone(); Callback::from(move |_| on_open.emit(None)) }}
                >
                    { "Close group" }
                </button>
            }
            <button
                type="button"
                class="group-strip-action"
                onclick={{ let on_new = props.on_new.clone(); Callback::from(move |_| on_new.emit(())) }}
            >
                { "+ Group" }
            </button>
        </nav>
    }
}

#[derive(Properties, PartialEq)]
pub(super) struct LaneHeaderProps {
    pub name: AttrValue,
    pub lane: GroupLane,
    /// The session's latest reply preview, shown while the agent has not set
    /// a status line of its own.
    pub fallback: Option<AttrValue>,
}

#[function_component(LaneHeader)]
pub(super) fn lane_header(props: &LaneHeaderProps) -> Html {
    let (status, from_agent) = match &props.lane.status_line {
        Some(line) => (Some(AttrValue::from(line.clone())), true),
        None => (
            props
                .fallback
                .clone()
                .map(first_line)
                .filter(|line| !line.is_empty()),
            false,
        ),
    };
    html! {
        <div class={classes!("lane-header", (props.lane.role == LaneRole::Lead).then_some("lead"))}>
            <div class="lane-title">
                <span class="lane-role">
                    { if props.lane.role == LaneRole::Lead { "Lead" } else { "Worker" } }
                </span>
                <span class="lane-name">{ &props.name }</span>
            </div>
            <div
                class={classes!("lane-status", (!from_agent).then_some("fallback"))}
                title={status.clone().unwrap_or_default()}
            >
                { status.unwrap_or(AttrValue::Static("No status yet")) }
            </div>
        </div>
    }
}

fn first_line(text: AttrValue) -> AttrValue {
    AttrValue::from(text.lines().next().unwrap_or("").trim().to_string())
}

#[derive(Properties, PartialEq)]
pub(super) struct GroupEditorProps {
    /// The group being edited; `None` creates one.
    pub group: Option<WorkingGroupInfo>,
    pub sessions: Vec<PortalSession>,
    pub on_close: Callback<()>,
    /// The saved group's id, or `None` once it is deleted.
    pub on_saved: Callback<Option<Uuid>>,
}

/// Lanes as the editor holds them: display order, one optional lead.
fn initial_lanes(group: Option<&WorkingGroupInfo>) -> Vec<LaneAssignment> {
    group
        .map(|group| {
            group
                .lanes
                .iter()
                .map(|lane| LaneAssignment {
                    session_id: lane.session_id,
                    role: lane.role,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[function_component(GroupEditor)]
pub(super) fn group_editor(props: &GroupEditorProps) -> Html {
    let portal = use_portal();
    let name = use_state(|| {
        props
            .group
            .as_ref()
            .map(|g| g.name.clone())
            .unwrap_or_default()
    });
    let goal = use_state(|| {
        props
            .group
            .as_ref()
            .and_then(|g| g.goal.clone())
            .unwrap_or_default()
    });
    let lanes = use_state(|| initial_lanes(props.group.as_ref()));
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let group_id = props.group.as_ref().map(|g| g.id);

    // Only sessions the user owns can join a group (the server refuses the
    // rest), and only home sessions: groups live on the home portal.
    let candidates: Vec<&PortalSession> = props
        .sessions
        .iter()
        .filter(|s| s.key.conn == crate::portal_client::ConnId::HOME)
        .filter(|s| s.info.my_role == SessionRole::Owner)
        .collect();

    let close = props.on_close.clone();
    let submit = {
        let (name, goal, lanes, busy, error) = (
            name.clone(),
            goal.clone(),
            lanes.clone(),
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
            let lanes_value = (*lanes).clone();
            let request = match group_id {
                Some(id) => portal.patch(&format!("/api/groups/{id}")),
                None => portal.post("/api/groups"),
            };
            let (busy, error, on_saved) = (busy.clone(), error.clone(), on_saved.clone());
            spawn_local(async move {
                let sent = match group_id {
                    Some(_) => {
                        let body = UpdateWorkingGroupRequest {
                            name: Some(trimmed),
                            goal: Some(goal_text),
                            lanes: Some(lanes_value),
                        };
                        utils::send_json(request, &body).await
                    }
                    None => {
                        let body = CreateWorkingGroupRequest {
                            name: trimmed,
                            goal: (!goal_text.is_empty()).then_some(goal_text),
                            lanes: lanes_value,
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
        let portal = portal.clone();
        let on_saved = props.on_saved.clone();
        Callback::from(move |_: MouseEvent| {
            if *busy {
                return;
            }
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

    let full = lanes.len() >= MAX_GROUP_LANES;

    html! {
        <FloatingPane overlay_class="launch-dialog-backdrop" pane_class="launch-dialog group-editor" on_close={props.on_close.clone()}>
            <form onsubmit={submit} aria-label={if group_id.is_some() { "Edit working group" } else { "New working group" }}>
                <h3>{ if group_id.is_some() { "Edit working group" } else { "New working group" } }</h3>
                <p class="launch-info">
                    { "Sessions in a group show side by side. A session belongs to one group at a time; adding it here moves it." }
                </p>
                <div class="launch-field">
                    <label for="group-name">{ "Name" }</label>
                    <input id="group-name" value={(*name).clone()} disabled={*busy}
                        oninput={{ let name = name.clone(); Callback::from(move |e: InputEvent| name.set(e.target_unchecked_into::<HtmlInputElement>().value())) }} />
                </div>
                <div class="launch-field">
                    <label for="group-goal">{ "Goal (optional)" }</label>
                    <textarea id="group-goal" rows="2" value={(*goal).clone()} disabled={*busy}
                        oninput={{ let goal = goal.clone(); Callback::from(move |e: InputEvent| goal.set(e.target_unchecked_into::<HtmlTextAreaElement>().value())) }} />
                </div>
                <div class="launch-field">
                    <span class="group-editor-label">{ format!("Sessions ({}/{MAX_GROUP_LANES})", lanes.len()) }</span>
                    <ul class="group-editor-sessions">
                        { for candidates.iter().map(|session| {
                            let id = session.info.id;
                            let lane = lanes.iter().find(|l| l.session_id == id).map(|l| l.role);
                            let on_toggle = {
                                let lanes = lanes.clone();
                                Callback::from(move |_: Event| {
                                    let mut next = (*lanes).clone();
                                    if let Some(at) = next.iter().position(|l| l.session_id == id) {
                                        next.remove(at);
                                    } else if next.len() < MAX_GROUP_LANES {
                                        next.push(LaneAssignment { session_id: id, role: LaneRole::Worker });
                                    }
                                    lanes.set(next);
                                })
                            };
                            let on_lead = {
                                let lanes = lanes.clone();
                                Callback::from(move |_: MouseEvent| {
                                    let make_lead = lanes.iter().any(|l| l.session_id == id && l.role != LaneRole::Lead);
                                    let mut next: Vec<LaneAssignment> = lanes.iter().map(|l| LaneAssignment {
                                        session_id: l.session_id,
                                        role: if make_lead && l.session_id == id { LaneRole::Lead } else { LaneRole::Worker },
                                    }).collect();
                                    // The lead's lane is shown first.
                                    if let Some(at) = next.iter().position(|l| l.role == LaneRole::Lead) {
                                        let lead = next.remove(at);
                                        next.insert(0, lead);
                                    }
                                    lanes.set(next);
                                })
                            };
                            let checkbox_id = format!("group-member-{id}");
                            html! {
                                <li key={id.to_string()} class="group-editor-session">
                                    <input type="checkbox" id={checkbox_id.clone()} checked={lane.is_some()}
                                        disabled={*busy || (lane.is_none() && full)} onchange={on_toggle} />
                                    <label for={checkbox_id}>
                                        <span class="group-editor-session-name">{ &session.info.session_name }</span>
                                        <span class="group-editor-session-host">{ &session.info.hostname }</span>
                                    </label>
                                    if lane.is_some() {
                                        <button type="button"
                                            class={classes!("group-editor-lead", (lane == Some(LaneRole::Lead)).then_some("active"))}
                                            aria-pressed={(lane == Some(LaneRole::Lead)).to_string()}
                                            disabled={*busy} onclick={on_lead}>
                                            { "Lead" }
                                        </button>
                                    }
                                </li>
                            }
                        }) }
                    </ul>
                </div>
                if let Some(message) = &*error { <p class="launch-error" role="alert">{ message }</p> }
                <div class="launch-actions">
                    if let Some(delete) = delete {
                        <button type="button" class="launch-button-cancel group-editor-delete" disabled={*busy} onclick={delete}>{ "Delete group" }</button>
                    }
                    <button type="button" class="launch-button-cancel" disabled={*busy} onclick={Callback::from(move |_| close.emit(()))}>{ "Cancel" }</button>
                    <button type="submit" class="launch-button" disabled={*busy}>{ if *busy { "Saving…" } else { "Save" } }</button>
                </div>
            </form>
        </FloatingPane>
    }
}
