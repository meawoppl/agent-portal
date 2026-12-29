//! The target belongs to the webhook on this portal; switching targets doesn't
//! require changing the phone's URL or signing secret.
use crate::components::{copy_button::CopyButton, ConfirmModal};
use crate::utils::{self, On401};
use gloo::timers::callback::Interval;
use gloo_net::http::Request;
use shared::api::{
    pebble::{PebbleConfig, UpdatePebbleConfig},
    SessionsResponse,
};
use shared::{SessionInfo, SessionStatus};
use uuid::Uuid;
use web_sys::HtmlSelectElement;
use yew::prelude::*;

const ENDPOINT: &str = "/api/pebble";

pub enum Msg {
    Load,
    Loaded(Result<PebbleConfig, String>),
    Sessions(Result<SessionsResponse, String>),
    Select(Option<Uuid>),
    Save(bool),
    ConfirmRotation(bool),
    ToggleReveal,
    Rotate,
    Updated(Result<PebbleConfig, String>),
    Refresh,
    Status(u64, Result<PebbleConfig, String>),
}

pub struct PebblePanel {
    config: Option<PebbleConfig>,
    sessions: Vec<SessionInfo>,
    selected: Option<Uuid>,
    issued_secret: Option<String>,
    rotating: bool,
    reveal: bool,
    busy: bool,
    session_error: Option<String>,
    error: Option<String>,
    notice: Option<&'static str>,
    // An older status read must never overwrite a subsequent local save.
    revision: u64,
    refresh_in_flight: bool,
    _timer: Interval,
}

impl Component for PebblePanel {
    type Message = Msg;
    type Properties = ();

    fn create(ctx: &Context<Self>) -> Self {
        ctx.link().send_message(Msg::Load);
        let link = ctx.link().clone();
        let timer = Interval::new(10_000, move || {
            if !gloo::utils::document().hidden() {
                link.send_message(Msg::Refresh);
            }
        });
        Self {
            config: None,
            sessions: Vec::new(),
            selected: None,
            issued_secret: None,
            rotating: false,
            reveal: false,
            busy: false,
            session_error: None,
            error: None,
            notice: None,
            revision: 0,
            refresh_in_flight: false,
            _timer: timer,
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Msg) -> bool {
        match msg {
            Msg::Load => {
                self.busy = true;
                self.error = None;
                ctx.link().send_future(async {
                    Msg::Loaded(
                        utils::fetch_json(ENDPOINT, On401::Logout)
                            .await
                            .map_err(|e| e.to_string()),
                    )
                });
                ctx.link().send_future(async {
                    Msg::Sessions(
                        utils::fetch_json("/api/sessions", On401::Logout)
                            .await
                            .map_err(|e| e.to_string()),
                    )
                });
            }
            Msg::Sessions(result) => match result {
                Ok(data) => {
                    self.sessions = data
                        .sessions
                        .into_iter()
                        .filter(|s| {
                            s.my_role.can_mutate()
                                && s.status != SessionStatus::Replaced
                                && s.scheduled_task_id.is_none()
                        })
                        .collect();
                    self.sessions
                        .sort_by_cached_key(|s| (s.session_name.to_lowercase(), s.id));
                    self.session_error = None;
                }
                Err(e) => {
                    self.session_error = Some(format!("Couldn't load target sessions ({e})."))
                }
            },
            Msg::Loaded(result) | Msg::Updated(result) => {
                self.busy = false;
                match result {
                    Ok(mut config) => {
                        if let Some(secret) = config.signing_secret.take() {
                            self.issued_secret = Some(secret);
                            self.reveal = false;
                        }
                        self.selected = config.target_session_id;
                        self.config = Some(config);
                        self.error = None;
                    }
                    Err(e) => {
                        self.error = Some(e);
                        self.notice = None;
                    }
                }
            }
            Msg::Select(id) => {
                self.selected = id;
                self.notice = None;
            }
            Msg::ToggleReveal => self.reveal = !self.reveal,
            Msg::ConfirmRotation(confirm) => self.rotating = confirm,
            Msg::Save(_) | Msg::Rotate => {
                if self.busy {
                    return false;
                }
                let update = match msg {
                    Msg::Save(enabled) => {
                        self.notice = Some(if enabled {
                            "Webhook settings saved."
                        } else {
                            "Webhook disabled."
                        });
                        Some(UpdatePebbleConfig {
                            enabled,
                            target_session_id: if enabled {
                                self.selected
                            } else {
                                self.config
                                    .as_ref()
                                    .and_then(|config| config.target_session_id)
                            },
                        })
                    }
                    _ => {
                        self.rotating = false;
                        self.notice =
                            Some("New signing secret issued. Update the secret in Pebble.");
                        None
                    }
                };
                self.busy = true;
                self.revision += 1;
                ctx.link().send_future(async move {
                    let response = match update {
                        Some(body) => utils::send_json(Request::put(ENDPOINT), &body).await,
                        None => Request::post("/api/pebble/rotate").send().await,
                    };
                    Msg::Updated(match response {
                        Ok(r) if r.ok() => r.json().await.map_err(|e| e.to_string()),
                        Ok(r) => Err(utils::error_body(r).await),
                        Err(e) => Err(e.to_string()),
                    })
                });
            }
            Msg::Refresh => {
                if self.busy
                    || self.refresh_in_flight
                    || !self.config.as_ref().is_some_and(|c| c.enabled)
                {
                    return false;
                }
                self.refresh_in_flight = true;
                let revision = self.revision;
                ctx.link().send_future(async move {
                    Msg::Status(
                        revision,
                        utils::fetch_json(ENDPOINT, On401::Ignore)
                            .await
                            .map_err(|e| e.to_string()),
                    )
                });
                return false;
            }
            Msg::Status(revision, result) => {
                self.refresh_in_flight = false;
                if revision != self.revision {
                    return false;
                }
                if let (Some(current), Ok(updated)) = (&mut self.config, result) {
                    if self.selected == current.target_session_id {
                        self.selected = updated.target_session_id;
                    }
                    self.config = Some(updated);
                }
            }
        }
        true
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();
        let retry = link.callback(|_| Msg::Load);
        html! {
            <section class="pebble-settings">
                <h2>{"Pebble Index"}</h2>
                <p class="section-description">{"Send ring recordings to a session as voice messages."}</p>
                if let Some(message) = &self.error {
                    <p role="alert">{message}</p>
                }
                if let Some(message) = &self.session_error {
                    <p role="alert">{message}{" "}<button disabled={self.busy} onclick={retry.clone()}>{"Retry"}</button></p>
                }
                if let Some(config) = &self.config {
                    {self.settings(ctx,config)}
                } else if self.busy {
                    <p role="status">{"Loading webhook settings…"}</p>
                } else {
                    <button onclick={retry}>{"Retry"}</button>
                }
            </section>
        }
    }
}

impl PebblePanel {
    fn settings(&self, ctx: &Context<Self>, config: &PebbleConfig) -> Html {
        let link = ctx.link();
        let eligible = self
            .selected
            .is_some_and(|id| self.sessions.iter().any(|s| s.id == id));
        let changed = self.selected != config.target_session_id;
        let on_session = link.callback(|event: Event| {
            Msg::Select(
                event
                    .target_unchecked_into::<HtmlSelectElement>()
                    .value()
                    .parse()
                    .ok(),
            )
        });
        html! {
            <>
                <label for="pebble-target">{"Target session"}</label>
                <select id="pebble-target" onchange={on_session} disabled={self.busy}>
                    <option value="" selected={self.selected.is_none()}>{"Choose a session"}</option>
                    if let Some(id) = self.selected.filter(|_| !eligible) {
                        <option value={id.to_string()} selected={true} disabled={true}>{"Previous target unavailable"}</option>
                    }
                    {for self.sessions.iter().map(|s| html!{
                        <option value={s.id.to_string()} selected={self.selected == Some(s.id)}>
                            {format!("{} · {}", s.session_name,shared::short_uuid(&s.id))}
                        </option>
                    })}
                </select>
                <div class="pebble-actions">
                    if config.enabled {
                        if changed {
                            <button disabled={self.busy || !eligible} onclick={link.callback(|_| Msg::Save(true))}>{"Save target"}</button>
                        }
                        <button disabled={self.busy} onclick={link.callback(|_| Msg::Save(false))}>{"Disable webhook"}</button>
                    } else {
                        <button disabled={self.busy || !eligible} onclick={link.callback(|_| Msg::Save(true))}>{"Enable webhook"}</button>
                    }
                    if !self.busy {
                        <span role="status">{self.notice.unwrap_or_default()}</span>
                    }
                </div>
                if let Some(url) = &config.webhook_url {
                    <h3>{"Connect the Pebble app"}</h3>
                    <ol>
                        <li>{"Under Index 01 Settings, open Webhook and choose a recording gesture."}</li>
                        <li>{"Paste the webhook URL, enable Sign requests, and enter the signing secret."}</li>
                        <li>{"Choose Transcription only for text, Both for playback, or Recording only for Portal transcription. Save and send a test event."}</li>
                    </ol>
                    <label for="pebble-url">{"Webhook URL"}</label>
                    <div class="pebble-value">
                        <input id="pebble-url" readonly={true} value={url.clone()}/>
                        <CopyButton text={url.clone()} title="Copy webhook URL"/>
                    </div>
                    if let Some(secret) = &self.issued_secret {
                        <label for="pebble-secret">{"Signing secret · copy before leaving this page"}</label>
                        <div class="pebble-value">
                            <input id="pebble-secret" type={if self.reveal { "text" } else { "password" }} readonly={true} autocomplete="off" value={secret.clone()}/>
                            <button type="button" onclick={link.callback(|_| Msg::ToggleReveal)} aria-controls="pebble-secret" aria-pressed={self.reveal.to_string()}>{if self.reveal { "Hide" } else { "Show" }}</button>
                            <CopyButton text={secret.clone()} title="Copy signing secret"/>
                        </div>
                    }
                    <div><button disabled={self.busy || !config.enabled} onclick={link.callback(|_| Msg::ConfirmRotation(true))}>{"Replace signing secret"}</button></div>
                    <h3>{"Delivery"}</h3>
                    <dl>
                        <dt>{"Last successful test"}</dt>
                        <dd>{config.last_test_at.as_deref().map(utils::format_timestamp).unwrap_or_else(|| "No test received".into())}</dd>
                        <dt>{"Last recording delivered"}</dt>
                        <dd>{config.last_delivery_at.as_deref().map(utils::format_timestamp).unwrap_or_else(|| "No recordings delivered".into())}</dd>
                    </dl>
                    if let Some(reason) = &config.last_error {
                        <p role="alert">{reason}</p>
                    }
                }
                if self.rotating {
                    <ConfirmModal title="Replace signing secret?" message="The current secret will stop working. Paste the new secret into each Pebble gesture that uses this webhook."
                        confirm_label="Replace secret" on_confirm={link.callback(|_| Msg::Rotate)} on_cancel={link.callback(|_| Msg::ConfirmRotation(false))}/>
                }
            </>
        }
    }
}
