//! The machine behind a shared computer: restart its controller, issue a new
//! enrollment code, retire the enrollment once it is empty, or revoke its
//! credential in an emergency.
//!
//! Emergency revocation is Portal-side fencing only: the machine's credential
//! stops working at once, but a machine that cannot be reached keeps running
//! whatever it already runs until someone stops it physically. The wording
//! says so, so nobody mistakes it for a remote power-off.

use shared::api::shared_hosts::{HostEnrollment, HostRole, SharedHostInfo};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

use crate::shared_hosts_api as api;
use crate::utils;

#[derive(Clone, Copy, PartialEq)]
enum Armed {
    Retire,
    Revoke,
}

#[derive(Properties, PartialEq)]
pub struct MachineSectionProps {
    pub host: SharedHostInfo,
    pub on_changed: Callback<()>,
}

#[function_component(MachineSection)]
pub fn machine_section(props: &MachineSectionProps) -> Html {
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    let notice = use_state(|| None::<String>);
    let enrollment = use_state(|| None::<HostEnrollment>);
    let armed = use_state(|| None::<Armed>);
    let host = &props.host;
    let id = host.id;
    let owner = host.role == HostRole::Owner;

    let run = {
        let (busy, error, notice, armed, on_changed) = (
            busy.clone(),
            error.clone(),
            notice.clone(),
            armed.clone(),
            props.on_changed.clone(),
        );
        move |call: std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>>>>,
              done: &'static str| {
            let (busy, error, notice, armed, on_changed) = (
                busy.clone(),
                error.clone(),
                notice.clone(),
                armed.clone(),
                on_changed.clone(),
            );
            busy.set(true);
            error.set(None);
            notice.set(None);
            armed.set(None);
            spawn_local(async move {
                match call.await {
                    Ok(()) => notice.set(Some(done.to_owned())),
                    Err(e) => error.set(Some(e)),
                }
                busy.set(false);
                on_changed.emit(());
            });
        }
    };
    let restart = {
        let run = run.clone();
        Callback::from(move |_: MouseEvent| {
            run(
                Box::pin(api::restart(id)),
                "Restart queued; the controller restarts when it next checks in.",
            )
        })
    };
    let confirm = {
        let (run, armed) = (run.clone(), armed.clone());
        Callback::from(move |_: MouseEvent| match *armed {
            Some(Armed::Retire) => run(
                Box::pin(api::retire_enrollment(id)),
                "Enrollment retired. Enroll the machine again to use it.",
            ),
            Some(Armed::Revoke) => run(
                Box::pin(api::emergency_revoke(id)),
                "Credential revoked. The computer stays drained until it is enrolled again.",
            ),
            None => {}
        })
    };
    let new_code = {
        let (busy, error, enrollment) = (busy.clone(), error.clone(), enrollment.clone());
        Callback::from(move |_: MouseEvent| {
            let (busy, error, enrollment) = (busy.clone(), error.clone(), enrollment.clone());
            busy.set(true);
            error.set(None);
            spawn_local(async move {
                match api::enrollment(id).await {
                    Ok(code) => enrollment.set(Some(code)),
                    Err(e) => error.set(Some(e)),
                }
                busy.set(false);
            });
        })
    };
    let arm = |what| {
        let armed = armed.clone();
        Callback::from(move |_: MouseEvent| armed.set(Some(what)))
    };
    let disarm = {
        let armed = armed.clone();
        Callback::from(move |_: MouseEvent| armed.set(None))
    };
    let empty = host.draining && host.running == 0;
    let disabled = *busy;

    html! {
        <section class="shared-host-block shared-host-machine">
            <h3>{ "Machine" }</h3>
            <p class="shared-host-hint">
                { match (&host.controller_version, host.observed_running) {
                    (Some(version), Some(n)) => format!("Controller v{version} reports {n} running."),
                    (Some(version), None) => format!("Controller v{version}; no recent report."),
                    (None, _) => "The machine has not reported yet.".to_owned(),
                } }
            </p>
            if let Some(message) = &*error {
                <div class="error-message"><p>{ message }</p></div>
            }
            if let Some(message) = &*notice {
                <p role="status">{ message.clone() }</p>
            }
            <div class="shared-host-actions">
                if host.can_control {
                    <button class="update-button stage-0" disabled={disabled} onclick={restart}>{ "Restart controller" }</button>
                }
                if owner {
                    <button class="update-button stage-0" disabled={disabled} onclick={new_code}>{ "New enrollment code" }</button>
                    <button class="update-button stage-0" disabled={disabled || !empty} onclick={arm(Armed::Retire)}
                        title={(!empty).then_some("Drain the computer and wait for its sessions to finish first")}>
                        { "Retire enrollment" }
                    </button>
                    <button class="update-button confirming" disabled={disabled} onclick={arm(Armed::Revoke)}>
                        { "Emergency revoke" }
                    </button>
                }
            </div>
            if let Some(code) = &*enrollment {
                <div class="shared-host-enrollment">
                    <code class="agent-install-command shared-host-enrollment-code">{ &code.code }</code>
                    <p class="shared-host-hint">{ format!("One-time code, expires {}.",
                        utils::format_timestamp(&code.expires_at.to_rfc3339())) }</p>
                </div>
            }
            if let Some(what) = *armed {
                <div class="shared-host-preview" role="group" aria-label="Confirm">
                    <p>{ match what {
                        Armed::Retire => "Retire this machine's enrollment? Its credential stops working and \
                            it must be enrolled again before anyone can launch on it.",
                        Armed::Revoke => "Revoke the machine's credential now? The Portal stops trusting it \
                            immediately and the computer stays drained until it is enrolled again. This \
                            does not power anything off: if the machine is unreachable, sessions already \
                            on it keep running until someone stops it there.",
                    } }</p>
                    <div class="shared-host-actions">
                        <button class="update-button confirming" disabled={disabled} onclick={confirm}>
                            { match what { Armed::Retire => "Retire", Armed::Revoke => "Revoke credential" } }
                        </button>
                        <button class="link-button" onclick={disarm}>{ "Cancel" }</button>
                    </div>
                </div>
            }
        </section>
    }
}
