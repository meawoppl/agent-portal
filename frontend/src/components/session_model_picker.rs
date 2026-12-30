//! The header's model chip, which also changes the session's model.
//!
//! Choosing a model saves it as the session's launch model and restarts a
//! running session on it (`PATCH /api/sessions/{id}/model`), so the change
//! survives later restarts, unlike typing `/model` into a Claude session.
//! The chip keeps showing the model the agent last reported, so it updates
//! once the restarted session's first reply names the new model.

use super::model_select::model_catalog;
use crate::portal_client::use_portal;
use crate::utils;
use shared::api::{SetSessionModelRequest, SetSessionModelResponse};
use shared::AgentType;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlSelectElement;
use yew::prelude::*;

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
    let notice = use_state(|| None::<String>);
    let catalog = model_catalog(props.agent_type);
    let initial = props
        .current
        .clone()
        .filter(|current| catalog.iter().any(|(cli, _, _)| cli == current))
        .or_else(|| catalog.first().map(|(cli, _, _)| cli.to_string()))
        .unwrap_or_default();
    let choice = use_state(|| initial.clone());

    // A new reported model means the switch landed; drop the pending note.
    {
        let notice = notice.clone();
        use_effect_with(props.current.clone(), move |_| {
            notice.set(None);
            || ()
        });
    }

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
        let (open, busy, error, notice, choice) = (
            open.clone(),
            busy.clone(),
            error.clone(),
            notice.clone(),
            choice.clone(),
        );
        let session_id = props.session_id;
        Callback::from(move |_: MouseEvent| {
            if *busy || choice.is_empty() {
                return;
            }
            busy.set(true);
            error.set(None);
            let model = (*choice).clone();
            let request = portal.patch(&format!("/api/sessions/{session_id}/model"));
            let (open, busy, error, notice) =
                (open.clone(), busy.clone(), error.clone(), notice.clone());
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
                        notice.set(Some(if done.restarting {
                            format!("Restarting on {}", done.model)
                        } else {
                            format!("Starts on {} when resumed", done.model)
                        }));
                        open.set(false);
                    }
                    Err(message) => error.set(Some(message)),
                }
            });
        })
    };

    let label = props.current.clone().unwrap_or_else(|| "Model".to_string());
    html! {
        <span class="session-model-picker">
            <button
                type="button"
                class="session-model"
                title="Model this session last reported. Click to change it."
                aria-expanded={(*open).to_string()}
                onclick={toggle}
            >
                { label }
            </button>
            if let Some(text) = &*notice {
                <span class="session-model-notice" role="status">{ text }</span>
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
