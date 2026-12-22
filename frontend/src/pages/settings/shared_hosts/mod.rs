//! Settings ▸ Computers ▸ Shared computers: machines shared with this
//! Portal's users through the shared-host control plane. They are separate
//! from the caller's personal launchers, which the Launchers table lists.
//!
//! The rows show what the caller may do and why (their role and its source);
//! managing access, capacity and drain happens in [`ManageHostDialog`].

mod create;
mod machine;
mod manage;
mod sessions;
mod transfer;

use shared::api::shared_hosts::{
    HostAccessSource, HostAudience, HostLaunchBlock, HostRole, SharedHostInfo,
    SharedHostOrganization,
};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

use crate::shared_hosts_api as api;
use create::AddSharedHostDialog;
use manage::ManageHostDialog;
use transfer::IncomingTransfers;

/// The caller's role, with where it comes from.
pub(crate) fn access_label(role: HostRole, source: HostAccessSource) -> &'static str {
    match (role, source) {
        (HostRole::Owner, HostAccessSource::OrganizationAdmin) => "Owner · organization admin",
        (HostRole::Owner, _) => "Owner",
        (HostRole::Manager, _) => "Manager · direct grant",
        (HostRole::Member, HostAccessSource::OrganizationAudience) => "Member · organization-wide",
        (HostRole::Member, _) => "Member · direct grant",
    }
}

pub(crate) fn audience_label(audience: HostAudience) -> &'static str {
    match audience {
        HostAudience::Private => "Private",
        HostAudience::Selected => "Selected people",
        HostAudience::Organization => "Everyone in the organization",
    }
}

/// Why a host cannot take a launch right now.
pub(crate) fn launch_block_label(block: HostLaunchBlock) -> &'static str {
    match block {
        HostLaunchBlock::Offline => "offline",
        HostLaunchBlock::Draining => "draining: no new sessions",
        HostLaunchBlock::AtCapacity => "at capacity",
    }
}

/// The status cell: availability, then load against the cap.
fn status_text(host: &SharedHostInfo) -> String {
    let load = format!("{}/{} sessions", host.running, host.max_sessions);
    match host.ineligible_reason {
        Some(block) => format!("{} · {load}", launch_block_label(block)),
        None if !host.online => format!("offline · {load}"),
        None => format!("online · {load}"),
    }
}

#[derive(Properties, PartialEq)]
struct HostRowProps {
    host: SharedHostInfo,
    on_manage: Callback<Uuid>,
}

#[function_component(HostRow)]
fn host_row(props: &HostRowProps) -> Html {
    let host = &props.host;
    let id = host.id;
    let manageable = host.can_manage_access || host.can_control;
    let status_class = classes!(
        "shared-host-status",
        if host.ineligible_reason.is_some() || !host.online {
            "shared-host-status--blocked"
        } else {
            "shared-host-status--ready"
        }
    );
    html! {
        <tr class="token-row shared-host-row">
            <td class="token-name">
                <span class="agents-host-name">{ &host.name }</span>
                <span class="shared-host-owner">{ format!("Owned by {}", host.owner_display) }</span>
            </td>
            <td class="shared-host-access">
                <span>{ access_label(host.role, host.access_source) }</span>
                <span class="shared-host-audience">{ audience_label(host.audience) }</span>
            </td>
            <td><span class={status_class}>{ status_text(host) }</span></td>
            <td class="token-actions">
                if manageable {
                    <button class="update-button stage-0" onclick={props.on_manage.reform(move |_| id)}>
                        { "Manage" }
                    </button>
                }
            </td>
        </tr>
    }
}

#[function_component(SharedHostsPanel)]
pub fn shared_hosts_panel() -> Html {
    // Access, capacity and drain changes arrive as launcher-change ticks.
    let refresh = crate::hooks::use_client_websocket().launcher_event_counter;
    let hosts = use_state(|| None::<Vec<SharedHostInfo>>);
    let organization = use_state(|| None::<SharedHostOrganization>);
    let error = use_state(|| None::<String>);
    let managing = use_state(|| None::<Uuid>);
    let adding = use_state(|| false);
    let revision = use_state(|| 0u32);

    {
        let (hosts, organization, error) = (hosts.clone(), organization.clone(), error.clone());
        use_effect_with((refresh, *revision), move |_| {
            spawn_local(async move {
                match api::list().await {
                    Ok(list) => {
                        hosts.set(Some(list));
                        error.set(None);
                    }
                    Err(e) => error.set(Some(e)),
                }
                // Only gates creating organization-owned computers; a Portal
                // without an organization simply offers personal ones.
                organization.set(api::organization().await.ok());
            });
            || ()
        });
    }

    let reload = {
        let revision = revision.clone();
        Callback::from(move |_: ()| revision.set(revision.wrapping_add(1)))
    };
    let on_manage = {
        let managing = managing.clone();
        Callback::from(move |id: Uuid| managing.set(Some(id)))
    };
    let close_manage = {
        let (managing, reload) = (managing.clone(), reload.clone());
        Callback::from(move |_: ()| {
            managing.set(None);
            reload.emit(());
        })
    };
    let open_add = {
        let adding = adding.clone();
        Callback::from(move |_: MouseEvent| adding.set(true))
    };
    let close_add = {
        let (adding, reload) = (adding.clone(), reload.clone());
        Callback::from(move |_: ()| {
            adding.set(false);
            reload.emit(());
        })
    };

    let mut rows = (*hosts).clone().unwrap_or_default();
    rows.sort_by_cached_key(|h| (h.name.to_lowercase(), h.id));

    html! {
        <section class="section-stack tokens-section shared-hosts-section">
            <div class="section-header shared-hosts-header">
                <div>
                    <h2>{ "Shared computers" }</h2>
                    <p class="section-description">
                        { "Computers shared with you or that you share. Sessions on a shared \
                           computer run in its workspace; nobody with access can read another \
                           person's sessions." }
                    </p>
                </div>
                <button class="update-button stage-0 shared-host-add" onclick={open_add}>
                    { "Add shared computer" }
                </button>
            </div>
            if let Some(message) = &*error {
                <div class="error-message"><p>{ message }</p></div>
            }
            <IncomingTransfers refresh={refresh} on_accepted={reload.clone()} />
            if hosts.is_none() && error.is_none() {
                <div class="loading"><div class="spinner"></div><p>{ "Loading shared computers..." }</p></div>
            } else if rows.is_empty() {
                <div class="empty-state"><p>{ "No shared computers yet." }</p></div>
            } else {
                <div class="table-container">
                    <table class="tokens-table shared-hosts-table">
                        <thead>
                            <tr>
                                <th>{ "Computer" }</th>
                                <th>{ "Your access" }</th>
                                <th>{ "Status" }</th>
                                <th></th>
                            </tr>
                        </thead>
                        <tbody>
                            { for rows.into_iter().map(|host| html! {
                                <HostRow key={host.id.to_string()} host={host.clone()} on_manage={on_manage.clone()} />
                            }) }
                        </tbody>
                    </table>
                </div>
            }
            if let Some(id) = *managing {
                <ManageHostDialog host_id={id} refresh={refresh}
                    organization={(*organization).clone()} on_close={close_manage} />
            }
            if *adding {
                <AddSharedHostDialog organization={(*organization).clone()} on_close={close_add} />
            }
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::api::shared_hosts::HostOwner;

    fn host(online: bool, block: Option<HostLaunchBlock>) -> SharedHostInfo {
        SharedHostInfo {
            id: Uuid::nil(),
            name: "gpu-1".into(),
            owner: HostOwner::User { id: Uuid::nil() },
            owner_display: "Ada".into(),
            audience: HostAudience::Selected,
            role: HostRole::Member,
            access_source: HostAccessSource::DirectGrant,
            online,
            running: 3,
            observed_running: Some(3),
            controller_version: Some("0.1.0".into()),
            max_sessions: 4,
            draining: block == Some(HostLaunchBlock::Draining),
            can_launch: block.is_none() && online,
            can_manage_access: false,
            can_control: false,
            ineligible_reason: block,
        }
    }

    #[test]
    fn status_names_the_launch_block_before_the_load() {
        assert_eq!(status_text(&host(true, None)), "online · 3/4 sessions");
        assert_eq!(
            status_text(&host(true, Some(HostLaunchBlock::Draining))),
            "draining: no new sessions · 3/4 sessions"
        );
        assert_eq!(
            status_text(&host(false, Some(HostLaunchBlock::Offline))),
            "offline · 3/4 sessions"
        );
    }

    #[test]
    fn access_names_its_source() {
        assert_eq!(
            access_label(HostRole::Owner, HostAccessSource::OrganizationAdmin),
            "Owner · organization admin"
        );
        assert_eq!(
            access_label(HostRole::Member, HostAccessSource::OrganizationAudience),
            "Member · organization-wide"
        );
        assert_eq!(
            access_label(HostRole::Manager, HostAccessSource::DirectGrant),
            "Manager · direct grant"
        );
    }
}
