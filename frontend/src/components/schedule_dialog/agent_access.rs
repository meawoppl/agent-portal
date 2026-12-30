use crate::utils::{self, On401};
use gloo_net::http::Request;
use shared::api::{ScheduleAccess, ScheduleSessionGrant, SessionsResponse};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlSelectElement;
use yew::prelude::*;

#[derive(PartialEq, Properties)]
pub(super) struct Props {
    pub task: Uuid,
}

#[function_component(AgentAccess)]
pub(super) fn agent_access(props: &Props) -> Html {
    let open = use_state(|| false);
    html! { <div class="sched-agent-access">
        <button class="sched-btn" type="button" aria-expanded={open.to_string()} onclick={{
            let open = open.clone(); Callback::from(move |_| open.set(!*open))
        }}>{"Agent access"}</button>
        if *open { <GrantEditor task={props.task}/> }
    </div> }
}

#[function_component(GrantEditor)]
fn grant_editor(props: &Props) -> Html {
    let data = use_state(|| None::<(Vec<(Uuid, String)>, Vec<ScheduleSessionGrant>)>);
    let session = use_state(|| None::<Uuid>);
    let error = use_state(|| None::<String>);
    let busy = use_state(|| false);
    let path = format!("/api/scheduled-tasks/{}/agent-access", props.task);
    {
        let (data, error, path) = (data.clone(), error.clone(), path.clone());
        use_effect_with(props.task, move |_| {
            spawn_local(async move {
                let result = async {
                    let sessions =
                        utils::fetch_json::<SessionsResponse>("/api/sessions", On401::Ignore)
                            .await?;
                    let grants =
                        utils::fetch_json::<Vec<ScheduleSessionGrant>>(&path, On401::Ignore)
                            .await?;
                    let mut choices: Vec<_> = sessions
                        .sessions
                        .into_iter()
                        .filter(|s| s.my_role == shared::SessionRole::Owner)
                        .map(|s| (s.id, format!("{} · {}", s.session_name, s.hostname)))
                        .collect();
                    for grant in &grants {
                        if !choices.iter().any(|(id, _)| *id == grant.session_id) {
                            choices.push((grant.session_id, grant.session_id.to_string()));
                        }
                    }
                    choices.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
                    Ok::<_, utils::FetchError>((choices, grants))
                }
                .await;
                match result {
                    Ok(result) => data.set(Some(result)),
                    Err(e) => error.set(Some(e.to_string())),
                }
            });
            || ()
        });
    }
    let select = {
        let session = session.clone();
        Callback::from(move |e: Event| {
            session.set(
                e.target_unchecked_into::<HtmlSelectElement>()
                    .value()
                    .parse()
                    .ok(),
            )
        })
    };
    let save = |access| {
        let (session, busy, data, error, path) = (
            session.clone(),
            busy.clone(),
            data.clone(),
            error.clone(),
            path.clone(),
        );
        Callback::from(move |_| {
            let (Some(id), Some((choices, mut grants))) = (*session, (*data).clone()) else {
                return;
            };
            let (busy, data, error, path) =
                (busy.clone(), data.clone(), error.clone(), path.clone());
            busy.set(true);
            error.set(None);
            spawn_local(async move {
                let grant = ScheduleSessionGrant {
                    session_id: id,
                    access,
                };
                match utils::send_json(Request::put(&utils::api_url(&path)), &grant).await {
                    Ok(resp) if resp.ok() => {
                        grants.retain(|g| g.session_id != id);
                        if access != ScheduleAccess::None {
                            grants.push(grant);
                        }
                        data.set(Some((choices, grants)));
                    }
                    Ok(resp) => error.set(Some(utils::error_body(resp).await)),
                    Err(e) => error.set(Some(e.to_string())),
                }
                busy.set(false);
            });
        })
    };
    let current = data
        .as_ref()
        .and_then(|(_, grants)| grants.iter().find(|g| Some(g.session_id) == *session))
        .map_or(ScheduleAccess::None, |g| g.access);
    html! { <div class="sched-agent-grants">
        if let Some((choices,grants))=&*data {
            <label>{"Session "}<select onchange={select} disabled={*busy}>
                <option value="">{"Choose a session"}</option>
                {for choices.iter().map(|(id,name)|html!{<option value={id.to_string()} selected={Some(*id)==*session}>{ match grants.iter().find(|g|g.session_id==*id).map(|g|g.access) {
                        Some(ScheduleAccess::View)=>format!("{name} (view)"),
                        Some(ScheduleAccess::Edit)=>format!("{name} (view and edit)"),
                        _=>name.clone(),
                    } }</option>})}
            </select></label>
            if session.is_some() {
                      <p>{"Edit access lets this session change the prompt that runs on this host, the timing, name, and enabled state."}</p>
                      {for [(ScheduleAccess::None,"No access"),(ScheduleAccess::View,"View"),(ScheduleAccess::Edit,"View and edit")].into_iter().map(|(access,label)|html!{
                          <button type="button" class="sched-btn" aria-pressed={(current==access).to_string()} disabled={*busy || current==access} onclick={save(access)}>{label}</button>
                      })}

            }
        } else if error.is_none() { <p>{"Loading agent access…"}</p> }
        if let Some(message)=&*error { <p role="alert" class="settings-error">{message}</p> }
    </div> }
}
