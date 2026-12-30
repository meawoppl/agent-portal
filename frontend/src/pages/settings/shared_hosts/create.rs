//! Add a shared computer: name it, choose its owner and capacity, then show
//! the one-time enrollment code the machine exchanges for its credential.

use shared::api::shared_hosts::{
    CreateSharedHost, HostEnrollment, HostOrganizationRole, HostOwner, SharedHostOrganization,
};
use shared::api::MeResponse;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlInputElement, HtmlSelectElement};
use yew::prelude::*;

use crate::components::DismissibleBackdrop;
use crate::shared_hosts_api as api;
use crate::utils::{self, On401};

const DEFAULT_CAPACITY: u32 = 4;

/// Whether the caller may create computers the organization owns.
pub(crate) fn can_create_for_organization(org: Option<&SharedHostOrganization>) -> bool {
    org.is_some_and(|org| org.role == Some(HostOrganizationRole::Admin))
}

async fn create_and_enroll(
    name: String,
    for_organization: Option<uuid::Uuid>,
    max_sessions: u32,
) -> Result<(String, HostEnrollment), String> {
    let owner = match for_organization {
        Some(id) => HostOwner::Organization { id },
        None => {
            let me = utils::fetch_json::<MeResponse>("/api/auth/me", On401::Logout)
                .await
                .map_err(|e| e.to_string())?;
            HostOwner::User { id: me.id }
        }
    };
    let host = api::create(&CreateSharedHost {
        name,
        owner,
        max_sessions,
    })
    .await?;
    let enrollment = api::enrollment(host.id).await?;
    Ok((host.name, enrollment))
}

#[derive(Properties, PartialEq)]
pub struct AddSharedHostDialogProps {
    pub organization: Option<SharedHostOrganization>,
    pub on_close: Callback<()>,
}

#[function_component(AddSharedHostDialog)]
pub fn add_shared_host_dialog(props: &AddSharedHostDialogProps) -> Html {
    let name_ref = use_node_ref();
    let owner_ref = use_node_ref();
    let capacity_ref = use_node_ref();
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let enrolled = use_state(|| None::<(String, HostEnrollment)>);
    let org_admin = can_create_for_organization(props.organization.as_ref());

    let onsubmit = {
        let (name_ref, owner_ref, capacity_ref) =
            (name_ref.clone(), owner_ref.clone(), capacity_ref.clone());
        let (busy, error, enrolled) = (busy.clone(), error.clone(), enrolled.clone());
        let org_id = props.organization.as_ref().map(|org| org.id);
        Callback::from(move |e: SubmitEvent| {
            e.prevent_default();
            let name = name_ref
                .cast::<HtmlInputElement>()
                .map(|input| input.value().trim().to_owned())
                .unwrap_or_default();
            if name.is_empty() {
                error.set(Some("Name the computer".into()));
                return;
            }
            let Ok(max_sessions) = capacity_ref
                .cast::<HtmlInputElement>()
                .map(|input| input.value())
                .unwrap_or_default()
                .trim()
                .parse::<u32>()
                .map_err(drop)
                .and_then(|n| if n > 0 { Ok(n) } else { Err(()) })
            else {
                error.set(Some(
                    "Capacity must be a whole number of sessions, at least 1".into(),
                ));
                return;
            };
            let for_organization = owner_ref
                .cast::<HtmlSelectElement>()
                .filter(|select| select.value() == "organization")
                .and(org_id);
            let (busy, error, enrolled) = (busy.clone(), error.clone(), enrolled.clone());
            busy.set(true);
            error.set(None);
            spawn_local(async move {
                match create_and_enroll(name, for_organization, max_sessions).await {
                    Ok(done) => enrolled.set(Some(done)),
                    Err(e) => error.set(Some(e)),
                }
                busy.set(false);
            });
        })
    };

    let close = props.on_close.reform(|_: MouseEvent| ());
    let body = if let Some((name, enrollment)) = &*enrolled {
        html! {
            <div class="shared-host-enrollment">
                <p>{ format!("{name} is ready to enroll. On that machine, enter this one-time code:") }</p>
                <code class="agent-install-command shared-host-enrollment-code">{ &enrollment.code }</code>
                <p class="shared-host-hint">
                    { format!("The code expires at {}. It can be used once.",
                        utils::format_timestamp(&enrollment.expires_at.to_rfc3339())) }
                </p>
            </div>
        }
    } else {
        html! {
            <form class="shared-host-create" {onsubmit}>
                <label class="shared-host-field">
                    { "Name" }
                    <input ref={name_ref} type="text" placeholder="build-box" disabled={*busy} />
                </label>
                <label class="shared-host-field">
                    { "Owner" }
                    <select ref={owner_ref} disabled={*busy || !org_admin}>
                        <option value="me" selected=true>{ "Me" }</option>
                        if let (true, Some(org)) = (org_admin, &props.organization) {
                            <option value="organization">{ org.name.clone() }</option>
                        }
                    </select>
                </label>
                <label class="shared-host-field">
                    { "Max concurrent sessions" }
                    <input ref={capacity_ref} type="number" min="1" inputmode="numeric"
                        value={DEFAULT_CAPACITY.to_string()} disabled={*busy} />
                </label>
                <button type="submit" class="agent-login-submit" disabled={*busy}>
                    { if *busy { "Creating…" } else { "Create and get enrollment code" } }
                </button>
            </form>
        }
    };

    html! {
        <DismissibleBackdrop class="agent-login-overlay" on_close={props.on_close.clone()}>
            <div class="agent-login-modal shared-host-modal" role="dialog" aria-label="Add shared computer">
                <div class="agent-login-header">
                    <h2>{ "Add shared computer" }</h2>
                    <button class="agent-login-close" aria-label="Close" onclick={close.clone()}>{ "×" }</button>
                </div>
                if let Some(message) = &*error {
                    <div class="error-message"><p>{ message }</p></div>
                }
                <div class="agent-login-body">{ body }</div>
                <div class="agent-login-footer">
                    <button class="link-button" onclick={close}>
                        { if enrolled.is_some() { "Done" } else { "Cancel" } }
                    </button>
                </div>
            </div>
        </DismissibleBackdrop>
    }
}
