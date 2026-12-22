//! Manage one shared computer: capacity and drain for its controllers, and
//! audience, people and ownership for whoever may reshare it.
//!
//! Anything that can remove someone's access is a two-step action: widening
//! or narrowing the audience is previewed first, and every removal asks
//! whether that person's running sessions keep running or stop.

use shared::api::shared_hosts::{
    GrantHostUser, HostAccessSource, HostAudience, HostAudiencePreview, HostAudiencePreviewRequest,
    HostGrantInfo, HostGrantRole, HostOwner, HostPrincipal, HostRole, RunningSessions,
    SetHostAudience, SharedHostAccess, SharedHostOrganization,
};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;
use yew::prelude::*;

use super::machine::MachineSection;
use super::sessions::HostSessions;
use super::transfer::TransferSection;
use super::{audience_label, status_text};
use crate::components::DismissibleBackdrop;
use crate::shared_hosts_api as api;

/// Run a mutation, then reload the host; failures land in `error`.
fn act<F>(
    busy: UseStateHandle<bool>,
    error: UseStateHandle<Option<String>>,
    reload: Callback<()>,
    call: F,
) where
    F: std::future::Future<Output = Result<(), String>> + 'static,
{
    busy.set(true);
    error.set(None);
    spawn_local(async move {
        if let Err(e) = call.await {
            error.set(Some(e));
        }
        busy.set(false);
        reload.emit(());
    });
}

fn grant_role_label(role: HostGrantRole) -> &'static str {
    match role {
        HostGrantRole::Manager => "Manager",
        HostGrantRole::Member => "Member",
    }
}

fn parse_grant_role(value: &str) -> HostGrantRole {
    match value {
        "manager" => HostGrantRole::Manager,
        _ => HostGrantRole::Member,
    }
}

/// The keep-running / stop choice shown before anyone loses access.
#[derive(Properties, PartialEq)]
struct RevokeChoiceProps {
    /// Sessions that the people losing access are running now.
    running: u32,
    busy: bool,
    on_choose: Callback<RunningSessions>,
    on_cancel: Callback<()>,
    /// Access the server says survives removing the grant. When some remains,
    /// nothing is stopped, so the choice is not offered.
    #[prop_or_default]
    remaining: Option<HostAccessSource>,
}

/// Why access survives removing a direct grant, as the revoke prompt says it.
fn remaining_access_text(source: HostAccessSource) -> &'static str {
    match source {
        HostAccessSource::OrganizationAudience => {
            "They keep access through the organization, so their sessions keep running and \
             they can still launch."
        }
        HostAccessSource::OrganizationAdmin => {
            "They keep access as an organization admin, so their sessions keep running and \
             they can still launch."
        }
        HostAccessSource::Owner | HostAccessSource::DirectGrant => {
            "They keep access another way, so their sessions keep running and they can still \
             launch."
        }
    }
}

#[function_component(RevokeChoice)]
fn revoke_choice(props: &RevokeChoiceProps) -> Html {
    let choose = |mode| props.on_choose.reform(move |_: MouseEvent| mode);
    if let Some(source) = props.remaining {
        return html! {
            <div class="shared-host-revoke" role="group" aria-label="Running sessions">
                <p>{ remaining_access_text(source) }</p>
                <div class="shared-host-actions">
                    <button class="update-button stage-0" disabled={props.busy}
                        onclick={choose(RunningSessions::KeepRunning)}>
                        { "Remove direct grant" }
                    </button>
                    <button class="link-button" disabled={props.busy} onclick={props.on_cancel.reform(|_: MouseEvent| ())}>
                        { "Cancel" }
                    </button>
                </div>
            </div>
        };
    }
    html! {
        <div class="shared-host-revoke" role="group" aria-label="Running sessions">
            <p>{ match props.running {
                0 => "No sessions are running for them now. New launches stop immediately.".to_owned(),
                1 => "1 session is running for them. New launches stop immediately; what about the running one?".to_owned(),
                n => format!("{n} sessions are running for them. New launches stop immediately; what about the running ones?"),
            } }</p>
            <div class="shared-host-actions">
                <button class="update-button stage-0" disabled={props.busy} onclick={choose(RunningSessions::KeepRunning)}>
                    { "Keep running" }
                </button>
                <button class="update-button confirming" disabled={props.busy} onclick={choose(RunningSessions::Stop)}>
                    { "Stop sessions" }
                </button>
                <button class="link-button" disabled={props.busy} onclick={props.on_cancel.reform(|_: MouseEvent| ())}>
                    { "Cancel" }
                </button>
            </div>
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct ManageHostDialogProps {
    pub host_id: Uuid,
    /// Ticks on server-side changes, so an open dialog stays current.
    pub refresh: u32,
    /// The Portal's organization: a transfer target besides people with access.
    pub organization: Option<SharedHostOrganization>,
    pub on_close: Callback<()>,
}

#[function_component(ManageHostDialog)]
pub fn manage_host_dialog(props: &ManageHostDialogProps) -> Html {
    let id = props.host_id;
    let access = use_state(|| None::<SharedHostAccess>);
    let error = use_state(|| None::<String>);
    let busy = use_state(|| false);
    let revision = use_state(|| 0u32);
    // Audience change awaiting confirmation, with its preview.
    let pending_audience = use_state(|| None::<(HostAudience, HostAudiencePreview)>);
    // The grant whose removal awaits the keep-running / stop choice.
    let revoking = use_state(|| None::<HostGrantInfo>);
    let capacity_ref = use_node_ref();
    let email_ref = use_node_ref();
    let new_role = use_state(|| HostGrantRole::Member);

    {
        let (access, error) = (access.clone(), error.clone());
        use_effect_with((id, props.refresh, *revision), move |&(id, _, _)| {
            spawn_local(async move {
                match api::access(id).await {
                    Ok(view) => access.set(Some(view)),
                    Err(e) => error.set(Some(e)),
                }
            });
            || ()
        });
    }
    let reload = {
        let revision = revision.clone();
        Callback::from(move |_: ()| revision.set(revision.wrapping_add(1)))
    };
    let on_close = props.on_close.clone();

    let Some(view) = (*access).clone() else {
        return html! {
            <DismissibleBackdrop class="agent-login-overlay" on_close={on_close.clone()}>
                <div class="agent-login-modal shared-host-modal">
                    if let Some(message) = &*error {
                        <div class="error-message"><p>{ message }</p></div>
                    } else {
                        <div class="loading"><div class="spinner"></div></div>
                    }
                </div>
            </DismissibleBackdrop>
        };
    };
    let host = view.host.clone();

    // Capacity and drain.
    let save_capacity = {
        let (busy, error, reload, capacity_ref) = (
            busy.clone(),
            error.clone(),
            reload.clone(),
            capacity_ref.clone(),
        );
        Callback::from(move |_: MouseEvent| {
            let value = capacity_ref
                .cast::<HtmlInputElement>()
                .map(|input| input.value())
                .unwrap_or_default();
            match value.trim().parse::<u32>() {
                Ok(max) if max > 0 => act(
                    busy.clone(),
                    error.clone(),
                    reload.clone(),
                    api::set_capacity(id, max),
                ),
                _ => error.set(Some(
                    "Capacity must be a whole number of sessions, at least 1".into(),
                )),
            }
        })
    };
    let toggle_drain = {
        let (busy, error, reload) = (busy.clone(), error.clone(), reload.clone());
        let draining = host.draining;
        Callback::from(move |_: MouseEvent| {
            act(
                busy.clone(),
                error.clone(),
                reload.clone(),
                api::set_drain(id, !draining),
            )
        })
    };

    // Audience: preview first, confirm second.
    let choose_audience = {
        let (busy, error, pending_audience) =
            (busy.clone(), error.clone(), pending_audience.clone());
        let current = host.audience;
        Callback::from(move |audience: HostAudience| {
            if audience == current {
                pending_audience.set(None);
                return;
            }
            let (busy, error, pending_audience) =
                (busy.clone(), error.clone(), pending_audience.clone());
            busy.set(true);
            error.set(None);
            spawn_local(async move {
                match api::preview_audience(id, &HostAudiencePreviewRequest { audience }).await {
                    Ok(preview) => pending_audience.set(Some((audience, preview))),
                    Err(e) => error.set(Some(e)),
                }
                busy.set(false);
            });
        })
    };
    let confirm_audience = {
        let (busy, error, reload, pending_audience) = (
            busy.clone(),
            error.clone(),
            reload.clone(),
            pending_audience.clone(),
        );
        Callback::from(move |on_revoke: RunningSessions| {
            if let Some((audience, _)) = (*pending_audience).clone() {
                pending_audience.set(None);
                act(
                    busy.clone(),
                    error.clone(),
                    reload.clone(),
                    api::set_audience(
                        id,
                        SetHostAudience {
                            audience,
                            on_revoke,
                        },
                    ),
                );
            }
        })
    };
    let cancel_audience = {
        let pending_audience = pending_audience.clone();
        Callback::from(move |_: ()| pending_audience.set(None))
    };

    // People.
    let add_person = {
        let (busy, error, reload, email_ref, new_role) = (
            busy.clone(),
            error.clone(),
            reload.clone(),
            email_ref.clone(),
            new_role.clone(),
        );
        Callback::from(move |e: SubmitEvent| {
            e.prevent_default();
            let Some(input) = email_ref.cast::<HtmlInputElement>() else {
                return;
            };
            let email = input.value().trim().to_owned();
            if email.is_empty() {
                return;
            }
            input.set_value("");
            let body = GrantHostUser {
                email,
                role: *new_role,
            };
            act(busy.clone(), error.clone(), reload.clone(), async move {
                api::grant(id, &body).await.map(drop)
            });
        })
    };
    let pick_new_role = {
        let new_role = new_role.clone();
        Callback::from(move |e: Event| {
            new_role.set(parse_grant_role(
                &e.target_unchecked_into::<web_sys::HtmlSelectElement>()
                    .value(),
            ))
        })
    };
    let change_role = {
        let (busy, error, reload) = (busy.clone(), error.clone(), reload.clone());
        move |user: Uuid| {
            let (busy, error, reload) = (busy.clone(), error.clone(), reload.clone());
            Callback::from(move |e: Event| {
                let role = parse_grant_role(
                    &e.target_unchecked_into::<web_sys::HtmlSelectElement>()
                        .value(),
                );
                act(
                    busy.clone(),
                    error.clone(),
                    reload.clone(),
                    api::set_role(id, user, role),
                );
            })
        }
    };
    let confirm_revoke = {
        let (busy, error, reload, revoking) = (
            busy.clone(),
            error.clone(),
            reload.clone(),
            revoking.clone(),
        );
        Callback::from(move |on_revoke: RunningSessions| {
            if let Some(grant) = (*revoking).clone() {
                revoking.set(None);
                act(
                    busy.clone(),
                    error.clone(),
                    reload.clone(),
                    api::revoke(id, grant.principal.id, on_revoke),
                );
            }
        })
    };
    let cancel_revoke = {
        let revoking = revoking.clone();
        Callback::from(move |_: ()| revoking.set(None))
    };

    let organization_owner = matches!(host.owner, HostOwner::Organization { .. });
    // Everyone with access, direct or inherited: the possible new owners.
    let people: Vec<HostPrincipal> = view
        .grants
        .iter()
        .map(|grant| grant.principal.clone())
        .chain(view.inherited.iter().map(|entry| entry.principal.clone()))
        .collect();

    let audiences = [
        HostAudience::Private,
        HostAudience::Selected,
        HostAudience::Organization,
    ];
    let disabled = *busy;

    html! {
        <DismissibleBackdrop class="agent-login-overlay" on_close={on_close.clone()}>
            <div class="agent-login-modal shared-host-modal" role="dialog" aria-label={format!("Manage {}", host.name)}>
                <div class="agent-login-header">
                    <h2>{ format!("Manage {}", host.name) }</h2>
                    <button class="agent-login-close" aria-label="Close" onclick={on_close.reform(|_: MouseEvent| ())}>{ "×" }</button>
                </div>
                <p class="shared-host-summary">
                    { format!("Owned by {} · {}", host.owner_display, status_text(&host)) }
                </p>
                if let Some(message) = &*error {
                    <div class="error-message"><p>{ message }</p></div>
                }

                if host.can_control {
                    <section class="shared-host-block">
                        <h3>{ "Capacity" }</h3>
                        <div class="shared-host-actions">
                            <label class="shared-host-field">
                                { "Max concurrent sessions" }
                                <input ref={capacity_ref} type="number" min="1" inputmode="numeric"
                                    value={host.max_sessions.to_string()} disabled={disabled} />
                            </label>
                            <button class="update-button stage-0" disabled={disabled} onclick={save_capacity}>{ "Save" }</button>
                        </div>
                        <div class="shared-host-actions">
                            <button class={classes!("update-button", if host.draining { "stage-0" } else { "confirming" })}
                                disabled={disabled} onclick={toggle_drain}>
                                { if host.draining { "Resume launches" } else { "Drain" } }
                            </button>
                            <span class="shared-host-hint">
                                { if host.draining {
                                    "Draining: no new sessions start; running sessions continue."
                                } else {
                                    "Draining stops new launches and lets running sessions finish."
                                } }
                            </span>
                        </div>
                    </section>
                }

                if host.can_manage_access {
                    <section class="shared-host-block">
                        <h3>{ "Who can launch" }</h3>
                        <div class="shared-host-audience-options" role="radiogroup" aria-label="Audience">
                            { for audiences.into_iter().map(|audience| {
                                let unavailable = audience == HostAudience::Organization && !organization_owner;
                                let selected = pending_audience.as_ref().map_or(host.audience, |(a, _)| *a) == audience;
                                let onchange = choose_audience.reform(move |_: Event| audience);
                                html! {
                                    <label class={classes!("shared-host-audience-option", unavailable.then_some("is-disabled"))}
                                        title={unavailable.then_some("Only an organization-owned computer can be shared organization-wide")}>
                                        <input type="radio" name="shared-host-audience" checked={selected}
                                            disabled={disabled || unavailable} {onchange} />
                                        { audience_label(audience) }
                                    </label>
                                }
                            }) }
                        </div>
                        if let Some((audience, preview)) = &*pending_audience {
                            <div class="shared-host-preview" role="status">
                                <p>{ format!("Change to “{}”?", audience_label(*audience)) }</p>
                                if !preview.gained.is_empty() {
                                    <p class="shared-host-gained">
                                        { format!("Gains access ({}): {}", preview.gained.len(), names(&preview.gained)) }
                                    </p>
                                }
                                if preview.lost.is_empty() {
                                    if preview.gained.is_empty() {
                                        <p>{ "Nobody gains or loses access." }</p>
                                    }
                                    <div class="shared-host-actions">
                                        <button class="update-button confirming" disabled={disabled}
                                            onclick={confirm_audience.reform(|_: MouseEvent| RunningSessions::KeepRunning)}>
                                            { "Confirm" }
                                        </button>
                                        <button class="link-button" onclick={cancel_audience.reform(|_: MouseEvent| ())}>{ "Cancel" }</button>
                                    </div>
                                } else {
                                    <p class="shared-host-lost">
                                        { format!("Loses access ({}): {}", preview.lost.len(), names(&preview.lost)) }
                                    </p>
                                    <RevokeChoice running={preview.lost_running_sessions} busy={disabled}
                                        on_choose={confirm_audience.clone()} on_cancel={cancel_audience.clone()} />
                                }
                            </div>
                        }

                        <h3>{ "People" }</h3>
                        if host.audience == HostAudience::Private && !view.grants.is_empty() {
                            <p class="shared-host-lost" role="note">
                                { "This computer is private, so the people below can't launch on it. \
                                   Choose “Selected people” to let them." }
                            </p>
                        }
                        if view.grants.is_empty() {
                            <p class="shared-host-hint">{ "No one has been given access directly." }</p>
                        } else {
                            <ul class="shared-host-grants">
                                { for view.grants.iter().map(|grant| {
                                    let user = grant.principal.id;
                                    let start_revoke = {
                                        let (revoking, grant) = (revoking.clone(), grant.clone());
                                        Callback::from(move |_: MouseEvent| revoking.set(Some(grant.clone())))
                                    };
                                    let is_revoking = revoking.as_ref().is_some_and(|g| g.principal.id == user);
                                    html! {
                                        <li key={user.to_string()} class="shared-host-grant">
                                            <span class="shared-host-grant-name">{ &grant.principal.display }</span>
                                            <span class="shared-host-grant-running">
                                                { format!("{} running", grant.running_sessions) }
                                            </span>
                                            <select aria-label={format!("Role for {}", grant.principal.display)}
                                                disabled={disabled} onchange={change_role(user)}>
                                                { for [HostGrantRole::Member, HostGrantRole::Manager].into_iter().map(|role| html! {
                                                    <option value={grant_role_label(role).to_lowercase()} selected={grant.role == role}>
                                                        { grant_role_label(role) }
                                                    </option>
                                                }) }
                                            </select>
                                            <button class="link-button" disabled={disabled} onclick={start_revoke}>{ "Remove" }</button>
                                            if is_revoking {
                                                <RevokeChoice running={grant.running_sessions} busy={disabled}
                                                    remaining={grant.remaining_access_source}
                                                    on_choose={confirm_revoke.clone()} on_cancel={cancel_revoke.clone()} />
                                            }
                                        </li>
                                    }
                                }) }
                            </ul>
                        }
                        if !view.inherited.is_empty() {
                            // Access from the organization: it does not depend on a
                            // direct grant, so removing one leaves this in place.
                            <ul class="shared-host-grants shared-host-inherited" aria-label="Access through the organization">
                                { for view.inherited.iter().map(|entry| html! {
                                    <li key={entry.principal.id.to_string()} class="shared-host-grant">
                                        <span class="shared-host-grant-name">{ &entry.principal.display }</span>
                                        <span class="shared-host-grant-running">
                                            { format!("{} running", entry.running_sessions) }
                                        </span>
                                        <span class="shared-host-audience">
                                            { inherited_label(entry.source) }
                                        </span>
                                    </li>
                                }) }
                            </ul>
                        }
                        <form class="shared-host-actions shared-host-add-person" onsubmit={add_person}>
                            <input ref={email_ref} type="email" placeholder="name@example.com"
                                aria-label="Email of the person to add" disabled={disabled} />
                            <select aria-label="Role" onchange={pick_new_role} disabled={disabled}>
                                <option value="member" selected={*new_role == HostGrantRole::Member}>{ "Member" }</option>
                                <option value="manager" selected={*new_role == HostGrantRole::Manager}>{ "Manager" }</option>
                            </select>
                            <button type="submit" class="update-button stage-0" disabled={disabled}>{ "Add" }</button>
                        </form>
                        <p class="shared-host-hint">
                            { "Members can launch. Managers can also set capacity and drain. \
                               Neither can see anyone else's sessions." }
                        </p>

                    </section>
                    <TransferSection host={host.clone()} people={people.clone()}
                        organization={props.organization.clone()} on_changed={reload.clone()} />
                }
                if host.can_control {
                    <HostSessions host_id={id} refresh={props.refresh} on_changed={reload.clone()} />
                }
                if host.can_control || host.role == HostRole::Owner {
                    <MachineSection host={host.clone()} on_changed={reload.clone()} />
                }
            </div>
        </DismissibleBackdrop>
    }
}

/// Where access that no direct grant gave comes from.
fn inherited_label(source: HostAccessSource) -> &'static str {
    match source {
        HostAccessSource::OrganizationAdmin => "organization admin",
        HostAccessSource::OrganizationAudience => "organization-wide",
        HostAccessSource::Owner => "owner",
        HostAccessSource::DirectGrant => "direct grant",
    }
}

fn names(principals: &[shared::api::shared_hosts::HostPrincipal]) -> String {
    principals
        .iter()
        .map(|p| p.display.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}
