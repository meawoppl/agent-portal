//! Offering a shared computer to a new owner. The recipient accepts the offer
//! (see [`IncomingTransfers`]); until then nothing changes. Only a drained
//! computer with nothing running can change hands, and the recipient enrolls
//! the machine again, so the confirmation spells all of that out first.

use shared::api::shared_hosts::{
    HostOwner, HostPrincipal, RunningSessions, SharedHostInfo, SharedHostOrganization,
    SharedHostTransferOffer, TransferSharedHost,
};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlSelectElement;
use yew::prelude::*;

use crate::shared_hosts_api as api;
use crate::utils;

/// Told to whoever confirms or accepts a transfer.
pub(crate) const OPERATOR_NOTICE: &str = "The cluster operator retains access to the \
    infrastructure. Existing workspace data stays on this cluster.";

/// Why a computer cannot be offered yet, if it cannot. `running` counts
/// sessions the Portal still expects (including ones stopping); the machine's
/// own report is separate and may lag or be missing while it is offline.
pub(crate) fn transfer_block(host: &SharedHostInfo) -> Option<String> {
    let observed = match host.observed_running {
        Some(n) => format!("{n} reported running by the machine"),
        None => "the machine has not reported".to_owned(),
    };
    if !host.draining {
        Some("Drain the computer first: only a drained computer can change owners.".into())
    } else if host.running > 0 || host.observed_running.is_some_and(|n| n > 0) {
        Some(format!(
            "Wait for sessions to finish: {} expected by the Portal, {observed}.",
            host.running
        ))
    } else {
        None
    }
}

#[derive(Properties, PartialEq)]
pub struct TransferSectionProps {
    pub host: SharedHostInfo,
    /// People who already have access: the possible new owners.
    pub people: Vec<HostPrincipal>,
    pub organization: Option<SharedHostOrganization>,
    pub on_changed: Callback<()>,
}

#[function_component(TransferSection)]
pub fn transfer_section(props: &TransferSectionProps) -> Html {
    let target = use_state(|| None::<HostOwner>);
    let confirming = use_state(|| false);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let offered = use_state(|| false);
    let host = &props.host;

    let mut choices: Vec<(HostOwner, String)> = Vec::new();
    if let Some(org) = &props.organization {
        let owner = HostOwner::Organization { id: org.id };
        if owner != host.owner {
            choices.push((owner, org.name.clone()));
        }
    }
    for person in &props.people {
        let owner = HostOwner::User { id: person.id };
        if owner != host.owner && !choices.iter().any(|(o, _)| *o == owner) {
            choices.push((owner, person.display.clone()));
        }
    }
    let value_of = |owner: &HostOwner| match owner {
        HostOwner::Organization { id } => format!("org:{id}"),
        HostOwner::User { id } => format!("user:{id}"),
    };

    let pick = {
        let (target, confirming) = (target.clone(), confirming.clone());
        let choices = choices.clone();
        Callback::from(move |e: Event| {
            let value = e.target_unchecked_into::<HtmlSelectElement>().value();
            target.set(
                choices
                    .iter()
                    .map(|(owner, _)| *owner)
                    .find(|owner| value_of(owner) == value),
            );
            confirming.set(false);
        })
    };
    let offer = {
        let (target, busy, error, offered, confirming, on_changed) = (
            target.clone(),
            busy.clone(),
            error.clone(),
            offered.clone(),
            confirming.clone(),
            props.on_changed.clone(),
        );
        let id = host.id;
        Callback::from(move |_: MouseEvent| {
            let Some(to) = *target else { return };
            let (busy, error, offered, confirming, on_changed) = (
                busy.clone(),
                error.clone(),
                offered.clone(),
                confirming.clone(),
                on_changed.clone(),
            );
            busy.set(true);
            error.set(None);
            spawn_local(async move {
                // The computer is empty, so nobody's sessions are at stake.
                let body = TransferSharedHost {
                    to,
                    on_revoke: RunningSessions::KeepRunning,
                };
                match api::transfer(id, body).await {
                    Ok(()) => {
                        offered.set(true);
                        confirming.set(false);
                    }
                    Err(e) => error.set(Some(e)),
                }
                busy.set(false);
                on_changed.emit(());
            });
        })
    };

    let block = transfer_block(host);
    let recipient = (*target).and_then(|t| {
        choices
            .iter()
            .find(|(o, _)| *o == t)
            .map(|(_, n)| n.clone())
    });

    html! {
        <section class="shared-host-block shared-host-transfer">
            <h3>{ "Ownership" }</h3>
            if let Some(message) = &*error {
                <div class="error-message"><p>{ message }</p></div>
            }
            if *offered {
                <p role="status">{ format!(
                    "Offered to {}. Nothing changes until they accept; the offer expires in 24 hours.",
                    recipient.clone().unwrap_or_default()
                ) }</p>
            }
            if choices.is_empty() {
                <p class="shared-host-hint">{ "Give someone access first to offer them the computer." }</p>
            } else {
                <div class="shared-host-actions">
                    <select aria-label="New owner" onchange={pick} disabled={*busy}>
                        <option value="" selected={target.is_none()}>{ "Choose a new owner" }</option>
                        { for choices.iter().map(|(owner, name)| html! {
                            <option value={value_of(owner)} selected={*target == Some(*owner)}>{ name.clone() }</option>
                        }) }
                    </select>
                    <button class="update-button stage-0" disabled={*busy || target.is_none()}
                        onclick={{ let confirming = confirming.clone(); Callback::from(move |_: MouseEvent| confirming.set(true)) }}>
                        { "Offer transfer" }
                    </button>
                </div>
            }
            if *confirming {
                <div class="shared-host-preview" role="group" aria-label="Confirm transfer">
                    <p>{ format!("Offer {} to {}?", host.name, recipient.unwrap_or_default()) }</p>
                    <ul class="shared-host-terms">
                        <li>{ "The computer must stay drained with nothing running until they accept." }</li>
                        <li>{ "Accepting retires this machine's enrollment; the new owner enrolls it again and the computer stays drained until they do." }</li>
                        <li>{ "Access resets to private: every current grant is removed." }</li>
                        <li>{ OPERATOR_NOTICE }</li>
                    </ul>
                    if let Some(reason) = &block {
                        <p class="shared-host-lost" role="alert">{ reason.clone() }</p>
                    }
                    <div class="shared-host-actions">
                        <button class="update-button confirming" disabled={*busy || block.is_some()} onclick={offer}>
                            { "Send offer" }
                        </button>
                        <button class="link-button"
                            onclick={{ let confirming = confirming.clone(); Callback::from(move |_: MouseEvent| confirming.set(false)) }}>
                            { "Cancel" }
                        </button>
                    </div>
                </div>
            }
        </section>
    }
}

#[derive(Properties, PartialEq)]
pub struct IncomingTransfersProps {
    pub refresh: u32,
    pub on_accepted: Callback<()>,
    pub organization: Option<SharedHostOrganization>,
}

/// Who an offer names as the new owner, and what accepting does, from the
/// point of view of whoever can accept it: the named user, or an admin of
/// the named organization.
fn offer_terms(to: HostOwner, organization: Option<&SharedHostOrganization>) -> (String, String) {
    match to {
        HostOwner::User { .. } => (
            "you".to_owned(),
            "Accepting makes you the owner and makes it private to you with no grants.".to_owned(),
        ),
        HostOwner::Organization { id } => {
            let name = organization
                .filter(|org| org.id == id)
                .map_or_else(|| "your organization".to_owned(), |org| org.name.clone());
            (
                name.clone(),
                format!(
                    "Accepting makes {name} the owner. It starts private with no grants; its \
                     admins manage it from here."
                ),
            )
        }
    }
}

/// Offers of computers made to the caller, with Accept.
#[function_component(IncomingTransfers)]
pub fn incoming_transfers(props: &IncomingTransfersProps) -> Html {
    let offers = use_state(Vec::<SharedHostTransferOffer>::new);
    let error = use_state(|| None::<String>);
    let busy = use_state(|| None::<Uuid>);
    let revision = use_state(|| 0u32);
    {
        let offers = offers.clone();
        use_effect_with((props.refresh, *revision), move |_| {
            spawn_local(async move {
                if let Ok(list) = api::transfer_offers().await {
                    offers.set(list);
                }
            });
            || ()
        });
    }
    if offers.is_empty() && error.is_none() {
        return html! {};
    }
    let accept = |offer: &SharedHostTransferOffer| {
        let (host, offer_id) = (offer.host_id, offer.offer_id);
        let (busy, error, revision, on_accepted) = (
            busy.clone(),
            error.clone(),
            revision.clone(),
            props.on_accepted.clone(),
        );
        Callback::from(move |_: MouseEvent| {
            let (busy, error, revision, on_accepted) = (
                busy.clone(),
                error.clone(),
                revision.clone(),
                on_accepted.clone(),
            );
            busy.set(Some(offer_id));
            error.set(None);
            spawn_local(async move {
                match api::accept_transfer(host, offer_id).await {
                    Ok(()) => on_accepted.emit(()),
                    // A replaced or expired offer, or a computer that is no
                    // longer empty: the server says which.
                    Err(e) => error.set(Some(e)),
                }
                busy.set(None);
                revision.set(revision.wrapping_add(1));
            });
        })
    };
    html! {
        <div class="shared-host-offers" role="region" aria-label="Transfer offers">
            if let Some(message) = &*error {
                <div class="error-message"><p>{ message }</p></div>
            }
            { for offers.iter().map(|offer| {
                let (recipient, effect) = offer_terms(offer.to, props.organization.as_ref());
                html! {
                    <div key={offer.offer_id.to_string()} class="shared-host-offer">
                        <p>
                            <strong>{ &offer.host_name }</strong>
                            { format!(" is offered to {recipient}. Expires {}.",
                                utils::format_timestamp(&offer.expires_at.to_rfc3339())) }
                        </p>
                        <p class="shared-host-hint">
                            { effect }
                            { " It stays drained until the machine is enrolled again. " }
                            { OPERATOR_NOTICE }
                        </p>
                        <button class="update-button confirming" disabled={busy.is_some()} onclick={accept(offer)}>
                            { if *busy == Some(offer.offer_id) {
                                "Accepting…".to_owned()
                            } else if matches!(offer.to, HostOwner::Organization { .. }) {
                                format!("Accept for {recipient}")
                            } else {
                                "Accept".to_owned()
                            } }
                        </button>
                    </div>
                }
            }) }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn org(id: Uuid) -> SharedHostOrganization {
        SharedHostOrganization {
            id,
            name: "Acme".into(),
            role: None,
            can_manage_members: false,
            members: Vec::new(),
        }
    }

    #[test]
    fn user_offers_speak_to_the_recipient() {
        let (who, effect) = offer_terms(HostOwner::User { id: Uuid::nil() }, None);
        assert_eq!(who, "you");
        assert!(effect.contains("private to you"));
    }

    #[test]
    fn organization_offers_name_the_organization() {
        let id = Uuid::new_v4();
        let (who, effect) = offer_terms(HostOwner::Organization { id }, Some(&org(id)));
        assert_eq!(who, "Acme");
        assert!(effect.contains("makes Acme the owner"));
        assert!(!effect.contains("to you"));
        let (who, _) = offer_terms(HostOwner::Organization { id }, None);
        assert_eq!(who, "your organization");
    }
}
