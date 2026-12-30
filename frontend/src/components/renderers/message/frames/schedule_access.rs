use crate::{
    portal_client::use_portal,
    utils::{self, On401},
};
use gloo_net::http::Request;
use shared::api::{ScheduleAccess, SchedulePermissionCard, ScheduledTaskListResponse};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlSelectElement;
use yew::prelude::*;
use yew_router::prelude::*;

#[derive(Properties, PartialEq)]
pub struct Props {
    pub session_id: Uuid,
    pub id: Uuid,
}

#[function_component(ScheduleCard)]
pub fn schedule_card(props: &Props) -> Html {
    let portal = use_portal();
    let archived = use_location().is_some_and(|l| l.path().starts_with("/history"));
    if archived || portal.is_linked() || !portal.can_write() {
        return html! {<span>{"Recurring task permission request"}</span>};
    }
    html! {<OwnerCard key={format!("{}:{}:{:?}",props.session_id,props.id,portal.account_id())} session_id={props.session_id} id={props.id}/>}
}

#[function_component(OwnerCard)]
fn owner_card(props: &Props) -> Html {
    let path = format!(
        "/api/sessions/{}/schedule-access-requests/{}",
        props.session_id, props.id
    );
    let info = use_state(|| None::<SchedulePermissionCard>);
    let tasks = use_state(Vec::<(Uuid, String)>::new);
    let selected = use_state(|| None::<Uuid>);
    let error = use_state(String::new);
    let busy = use_state(|| false);
    {
        let (info, tasks, error) = (info.clone(), tasks.clone(), error.clone());
        use_effect_with(path.clone(), move |path| {
            let path = path.clone();
            spawn_local(async move {
                match utils::fetch_json::<SchedulePermissionCard>(&path, On401::Ignore).await {
                    Ok(card) => {
                        let pending = card.status == "Pending";
                        info.set(Some(card));
                        if pending {
                            match utils::fetch_json::<ScheduledTaskListResponse>(
                                "/api/scheduled-tasks",
                                On401::Ignore,
                            )
                            .await
                            {
                                Ok(list) => tasks.set(
                                    list.tasks
                                        .into_iter()
                                        .map(|t| {
                                            (t.id, format!("{} · {}", t.fields.name, t.hostname))
                                        })
                                        .collect(),
                                ),
                                Err(e) => error.set(e.to_string()),
                            }
                        }
                    }
                    Err(_) => error.set("Only the session owner can review this request.".into()),
                }
            });
            || ()
        });
    }
    let decide = |approve: bool| {
        let (info, busy, path, error, selected) = (
            info.clone(),
            busy.clone(),
            path.clone(),
            error.clone(),
            selected.clone(),
        );
        Callback::from(move |_| {
            let task = if approve { *selected } else { None };
            if *busy || (approve && task.is_none()) {
                return;
            }
            busy.set(true);
            let (info, busy, path, error) =
                (info.clone(), busy.clone(), path.clone(), error.clone());
            spawn_local(async move {
                match utils::send_json(Request::post(&utils::api_url(&path)), &task).await {
                    Ok(r) if r.ok() => match r.json::<SchedulePermissionCard>().await {
                        Ok(card) => {
                            info.set(Some(card));
                            error.set(String::new());
                        }
                        Err(e) => error.set(e.to_string()),
                    },
                    Ok(r) => {
                        error.set(utils::error_body(r).await);
                        if let Ok(card) = utils::fetch_json(&path, On401::Ignore).await {
                            info.set(Some(card));
                        }
                    }
                    Err(e) => error.set(e.to_string()),
                }
                busy.set(false);
            });
        })
    };
    html! {<section class="permission-prompt" aria-live="polite" aria-label="Recurring task permission">
        <strong>{"Recurring task permission"}</strong>
        if let Some(card)=&*info {
            <p>{if card.access==ScheduleAccess::Edit {"Allow this session to view and edit one recurring task?"}else{"Allow this session to view one recurring task?"}}</p>
            if card.status=="Pending" {
                <p>{"Access lasts until you revoke it in Schedule settings."}</p>
                <label>{"Task "} <select onchange={{let selected=selected.clone();Callback::from(move |e:Event|selected.set(e.target_unchecked_into::<HtmlSelectElement>().value().parse().ok()))}}>
                    <option value="">{"Choose a recurring task"}</option>
                    {for tasks.iter().map(|(id,name)|html!{<option value={id.to_string()}>{name}</option>})}
                </select></label>
                <div class="secret-access-actions"><button class="secret-button secret-button--primary" disabled={*busy || selected.is_none()} onclick={decide(true)}>{"Allow"}</button>
                <button class="secret-button" disabled={*busy} onclick={decide(false)}>{"Deny"}</button></div>
            } else {<p>{&card.status}</p>}
        }
        if !error.is_empty(){<p role="alert">{&*error}</p>}
    </section>}
}
