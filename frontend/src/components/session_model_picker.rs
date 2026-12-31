//! The header's model chip, which also changes the session's model.
//!
//! Choosing a model saves it as the session's launch model and restarts a
//! running session on it (`PATCH /api/sessions/{id}/model`), so the change
//! survives later restarts, unlike typing `/model` into a Claude session.
//! Until the restarted session's first reply reports a model, the chip shows
//! the chosen model marked as starting, so a successful switch never looks
//! like nothing happened. The reported model takes over once a reply names
//! one, whatever it is called (an alias such as `opus` reports its full id).

use super::model_select::model_catalog;
use crate::portal_client::use_portal;
use crate::utils;
use shared::api::{SetSessionModelRequest, SetSessionModelResponse};
use shared::AgentType;
use std::cell::RefCell;
use std::collections::HashMap;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlSelectElement;
use yew::prelude::*;

/// The chosen model, the model reported when it was chosen, and when (ms).
type PendingSwitch = (String, Option<String>, f64);

thread_local! {
    /// Switches awaiting their first reply, per session: the chosen model, the
    /// model reported when it was chosen, and when. Tab memory, so the
    /// starting label survives switching sessions (the phone unmounts views).
    static PENDING: RefCell<HashMap<Uuid, PendingSwitch>> = RefCell::default();
}

/// A switch still unconfirmed after this long stops claiming to be starting,
/// so a failed switch cannot mislabel the session indefinitely.
const PENDING_TIMEOUT_MS: f64 = 20.0 * 60.0 * 1000.0;

/// The chosen model, while no reply since the switch has reported a model.
fn pending_model(session_id: Uuid, current: Option<&str>) -> Option<String> {
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let (chosen, reported_then, at) = pending.get(&session_id)?.clone();
        if current == Some(chosen.as_str())
            || current != reported_then.as_deref()
            || js_sys::Date::now() - at > PENDING_TIMEOUT_MS
        {
            pending.remove(&session_id);
            return None;
        }
        Some(chosen)
    })
}

#[derive(Properties, PartialEq)]
pub struct SessionModelPickerProps {
    pub session_id: Uuid,
    pub agent_type: AgentType,
    /// The model the agent last reported, if any turn has reported one.
    pub current: Option<String>,
}

#[function_component(SessionModelPicker)]
pub fn session_model_picker(props: &SessionModelPickerProps) -> Html {
    let portal = use_portal();
    let open = use_state(|| false);
    let busy = use_state(|| false);
    let error = use_state(|| None::<String>);
    // Bumped to re-render once a switch is recorded in `PENDING`.
    let switched = use_state(|| 0u32);
    let catalog = model_catalog(props.agent_type);
    let initial = props
        .current
        .clone()
        .filter(|current| catalog.iter().any(|(cli, _, _)| cli == current))
        .or_else(|| catalog.first().map(|(cli, _, _)| cli.to_string()))
        .unwrap_or_default();
    let choice = use_state(|| initial.clone());

    let toggle = {
        let open = open.clone();
        let error = error.clone();
        let choice = choice.clone();
        Callback::from(move |_: MouseEvent| {
            error.set(None);
            choice.set(initial.clone());
            open.set(!*open);
        })
    };
    let on_select = {
        let choice = choice.clone();
        Callback::from(move |e: Event| {
            let select: HtmlSelectElement = e.target_unchecked_into();
            choice.set(select.value());
        })
    };
    let apply = {
        let (open, busy, error, switched, choice) = (
            open.clone(),
            busy.clone(),
            error.clone(),
            switched.clone(),
            choice.clone(),
        );
        let session_id = props.session_id;
        let reported = props.current.clone();
        Callback::from(move |_: MouseEvent| {
            if *busy || choice.is_empty() {
                return;
            }
            busy.set(true);
            error.set(None);
            let model = (*choice).clone();
            let request = portal.patch(&format!("/api/sessions/{session_id}/model"));
            let (open, busy, error, switched, reported) = (
                open.clone(),
                busy.clone(),
                error.clone(),
                switched.clone(),
                reported.clone(),
            );
            spawn_local(async move {
                let result = async {
                    let response = utils::send_json(request, &SetSessionModelRequest { model })
                        .await
                        .map_err(|e| e.to_string())?;
                    if !response.ok() {
                        return Err(utils::error_body(response).await);
                    }
                    response
                        .json::<SetSessionModelResponse>()
                        .await
                        .map_err(|e| e.to_string())
                }
                .await;
                busy.set(false);
                match result {
                    Ok(done) => {
                        PENDING.with(|pending| {
                            pending
                                .borrow_mut()
                                .insert(session_id, (done.model, reported, js_sys::Date::now()));
                        });
                        switched.set(*switched + 1);
                        open.set(false);
                    }
                    Err(message) => error.set(Some(message)),
                }
            });
        })
    };

    let pending = pending_model(props.session_id, props.current.as_deref());
    let label = pending
        .clone()
        .or_else(|| props.current.clone())
        .unwrap_or_else(|| "Model".to_string());
    let title = if pending.is_some() {
        "Switching to this model. The session shows it here as confirmed once it replies."
    } else {
        "Model this session last reported. Click to change it."
    };
    html! {
        <span class="session-model-picker">
            <button
                type="button"
                class={classes!("session-model", pending.is_some().then_some("pending"))}
                {title}
                aria-expanded={(*open).to_string()}
                onclick={toggle}
            >
                { label }
            </button>
            if pending.is_some() {
                <span class="session-model-notice" role="status">{ "starting" }</span>
            }
            if *open {
                <div class="session-model-popover" role="dialog" aria-label="Change model">
                    <select aria-label="Model" onchange={on_select} disabled={*busy}>
                        { for catalog.iter().map(|(cli, name, _)| html! {
                            <option value={*cli} selected={*choice == *cli}>{ *name }</option>
                        }) }
                    </select>
                    <p class="session-model-hint">
                        { "The session restarts on this model and keeps its conversation. A reply in progress is interrupted." }
                    </p>
                    if let Some(message) = &*error {
                        <p class="session-model-error" role="alert">{ message }</p>
                    }
                    <button type="button" class="session-model-apply" onclick={apply} disabled={*busy || choice.is_empty()}>
                        { if *busy { "Switching..." } else { "Restart on this model" } }
                    </button>
                </div>
            }
        </span>
    }
}
