//! The sessions on a shared computer, for whoever controls it: who started
//! each, its worker phase and any failure, with Stop. No transcript or title
//! is exposed; controlling a computer does not grant reading its sessions.

use shared::api::shared_hosts::SharedHostSessionInfo;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

use crate::shared_hosts_api as api;

/// A worker phase as people read it.
pub(crate) fn phase_label(phase: &str) -> String {
    let words = phase.replace(['_', '-'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Unknown".to_owned(),
    }
}

/// What Stop can do for a worker in `phase`.
#[derive(Debug, PartialEq)]
enum StopControl {
    /// Pending or running: it can be stopped.
    Available,
    /// Already asked to stop and waiting on the machine.
    InProgress,
    /// Stopped or failed: nothing left to stop.
    None,
}

fn stop_control(phase: &str) -> StopControl {
    match phase {
        "stopping" => StopControl::InProgress,
        "stopped" | "failed" => StopControl::None,
        _ => StopControl::Available,
    }
}

#[derive(Properties, PartialEq)]
pub struct HostSessionsProps {
    pub host_id: Uuid,
    pub refresh: u32,
    pub on_changed: Callback<()>,
}

#[function_component(HostSessions)]
pub fn host_sessions(props: &HostSessionsProps) -> Html {
    let id = props.host_id;
    let sessions = use_state(|| None::<Vec<SharedHostSessionInfo>>);
    let error = use_state(|| None::<String>);
    let stopping = use_state(|| None::<Uuid>);
    let revision = use_state(|| 0u32);
    {
        let (sessions, error) = (sessions.clone(), error.clone());
        use_effect_with((id, props.refresh, *revision), move |&(id, _, _)| {
            spawn_local(async move {
                match api::sessions(id).await {
                    Ok(list) => sessions.set(Some(list)),
                    Err(e) => error.set(Some(e)),
                }
            });
            || ()
        });
    }
    let stop = |session: Uuid| {
        let (stopping, error, revision, on_changed) = (
            stopping.clone(),
            error.clone(),
            revision.clone(),
            props.on_changed.clone(),
        );
        Callback::from(move |_: MouseEvent| {
            let (stopping, error, revision, on_changed) = (
                stopping.clone(),
                error.clone(),
                revision.clone(),
                on_changed.clone(),
            );
            stopping.set(Some(session));
            error.set(None);
            spawn_local(async move {
                if let Err(e) = api::stop_session(id, session).await {
                    error.set(Some(e));
                }
                stopping.set(None);
                revision.set(revision.wrapping_add(1));
                on_changed.emit(());
            });
        })
    };

    html! {
        <section class="shared-host-block shared-host-sessions">
            <h3>{ "Sessions" }</h3>
            if let Some(message) = &*error {
                <div class="error-message"><p>{ message }</p></div>
            }
            { match &*sessions {
                None => html! { <p class="shared-host-hint">{ "Loading…" }</p> },
                Some(list) if list.is_empty() => html! { <p class="shared-host-hint">{ "Nothing is running." }</p> },
                Some(list) => html! {
                    <ul class="shared-host-grants">
                        { for list.iter().map(|s| html! {
                            <li key={s.session_id.to_string()} class="shared-host-grant">
                                <span class="shared-host-grant-name">{ &s.started_by.display }</span>
                                <span class="shared-host-grant-running">
                                    { format!("{} · {} · since {}", s.agent_type.display_name(),
                                        phase_label(&s.phase), s.started_at.format("%Y-%m-%d %H:%M")) }
                                </span>
                                if let Some(reason) = &s.failure_reason {
                                    <span class="shared-host-failure">{ reason.clone() }</span>
                                }
                                { match stop_control(&s.phase) {
                                    StopControl::Available => html! {
                                        <button class="link-button" disabled={stopping.is_some()} onclick={stop(s.session_id)}>
                                            { if *stopping == Some(s.session_id) { "Stopping…" } else { "Stop" } }
                                        </button>
                                    },
                                    StopControl::InProgress => html! {
                                        <button class="link-button" disabled=true>{ "Stopping…" }</button>
                                    },
                                    StopControl::None => html! {},
                                } }
                            </li>
                        }) }
                    </ul>
                },
            } }
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::{phase_label, stop_control, StopControl};

    #[test]
    fn stop_follows_the_worker_phase() {
        assert_eq!(stop_control("pending"), StopControl::Available);
        assert_eq!(stop_control("running"), StopControl::Available);
        assert_eq!(stop_control("stopping"), StopControl::InProgress);
        assert_eq!(stop_control("stopped"), StopControl::None);
        assert_eq!(stop_control("failed"), StopControl::None);
    }

    #[test]
    fn phases_read_as_words() {
        assert_eq!(phase_label("stopping"), "Stopping");
        assert_eq!(phase_label("image_pull_failed"), "Image pull failed");
        assert_eq!(phase_label(""), "Unknown");
    }
}
