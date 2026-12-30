use crate::components::{group_messages, MessageGroupRenderer};
use crate::pages::dashboard::session_rail::{ActivityRef, BroadcastRef, SessionRail};
use crate::pages::dashboard::{PortalSession, RailPosition};
use crate::portal_client::{use_portal, SessionKey};
use gloo::timers::callback::Interval;
use gloo_net::http::Request;
use shared::{PortalMeta, SessionInfo};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;
use yew::prelude::*;

const PLAYBACK_MS: u32 = 1_400;
const DEMO_FIXTURES_URL: &str = "/demo-fixtures.json";

/// How many fixture events each scenario has revealed so far.
///
/// A reducer rather than `use_state`, and that is load-bearing: the playback
/// `Interval` is created once and lives across renders, and a `UseStateHandle`
/// moved into it derefs to the value from the render that created it. Reading
/// `*revealed_counts` there always saw the initial `[1, ..]`, so playback
/// advanced to 2 events and stuck. `dispatch` applies the tick to live state.
#[derive(Clone, PartialEq)]
struct Playback {
    counts: Vec<usize>,
    lengths: Vec<usize>,
}

enum PlaybackAction {
    Tick,
    Reset(Vec<usize>),
}

impl Playback {
    fn start(lengths: Vec<usize>) -> Self {
        Self {
            counts: vec![1; lengths.len()],
            lengths,
        }
    }

    fn shown(&self, scenario: usize) -> usize {
        self.counts.get(scenario).copied().unwrap_or(0)
    }
}

impl Reducible for Playback {
    type Action = PlaybackAction;

    /// Reveal one more event in every scenario, and start over once all of
    /// them have shown everything.
    fn reduce(self: Rc<Self>, action: PlaybackAction) -> Rc<Self> {
        match action {
            PlaybackAction::Reset(lengths) => Rc::new(Self::start(lengths)),
            PlaybackAction::Tick => {
                let all_done = self
                    .counts
                    .iter()
                    .zip(&self.lengths)
                    .all(|(shown, total)| shown >= total);
                let counts = if all_done {
                    vec![1; self.lengths.len()]
                } else {
                    self.counts
                        .iter()
                        .zip(&self.lengths)
                        .map(|(shown, total)| (*shown + 1).min(*total))
                        .collect()
                };
                Rc::new(Self {
                    counts,
                    lengths: self.lengths.clone(),
                })
            }
        }
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct DemoMessage {
    content: String,
    meta: PortalMeta,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct DemoScenario {
    session: SessionInfo,
    messages: Vec<DemoMessage>,
}

#[derive(Clone, PartialEq)]
enum DemoFixturesState {
    Loading,
    Ready(Vec<DemoScenario>),
    Error(String),
}

async fn fetch_demo_scenarios() -> Result<Vec<DemoScenario>, String> {
    let response = Request::get(DEMO_FIXTURES_URL)
        .send()
        .await
        .map_err(|err| format!("Failed to fetch demo fixtures: {err}"))?;
    if !response.ok() {
        return Err(format!(
            "Failed to load demo fixtures (HTTP {})",
            response.status()
        ));
    }
    response
        .json::<Vec<DemoScenario>>()
        .await
        .map_err(|err| format!("Failed to parse demo fixtures: {err}"))
}

#[function_component(DemoPage)]
pub fn demo_page() -> Html {
    let portal = use_portal();
    let fixtures = use_state(|| DemoFixturesState::Loading);
    let focused_index = use_state(|| 0usize);
    let playing = use_state(|| false);
    let playback = use_reducer(|| Playback::start(Vec::new()));
    let messages_ref = use_node_ref();
    let current_user_id = current_user_uuid().to_string();

    {
        let fixtures = fixtures.clone();
        let playback = playback.clone();
        use_effect_with((), move |_| {
            let alive = Rc::new(std::cell::Cell::new(true));
            let check = alive.clone();
            spawn_local(async move {
                let result = fetch_demo_scenarios().await;
                if !check.get() {
                    return;
                }
                match result {
                    Ok(scenarios) => {
                        let lengths = scenarios.iter().map(|s| s.messages.len()).collect();
                        playback.dispatch(PlaybackAction::Reset(lengths));
                        fixtures.set(DemoFixturesState::Ready(scenarios));
                    }
                    Err(err) => fixtures.set(DemoFixturesState::Error(err)),
                }
            });
            move || alive.set(false)
        });
    }

    {
        let playback = playback.clone();
        use_effect_with(*playing, move |playing| {
            let interval = playing.then(|| {
                Interval::new(PLAYBACK_MS, move || playback.dispatch(PlaybackAction::Tick))
            });
            move || drop(interval)
        });
    }

    let scenarios: &[DemoScenario] = match &*fixtures {
        DemoFixturesState::Ready(items) => items.as_slice(),
        _ => &[],
    };

    let focused_index_value = (*focused_index).min(scenarios.len().saturating_sub(1));
    let active_scenario = scenarios.get(focused_index_value);
    let shown = active_scenario
        .map(|scenario| {
            if *playing {
                playback.shown(focused_index_value)
            } else {
                scenario.messages.len()
            }
        })
        .unwrap_or(0);

    {
        let messages_ref = messages_ref.clone();
        use_effect_with(
            (focused_index_value, shown, *playing),
            move |(_, _, playing)| {
                if let Some(el) = messages_ref.cast::<HtmlElement>() {
                    el.set_scroll_top(if *playing { el.scroll_height() } else { 0 });
                }
            },
        );
    }

    let on_select = {
        let focused_index = focused_index.clone();
        Callback::from(move |index: usize| focused_index.set(index))
    };

    let body = match (&*fixtures, active_scenario) {
        (DemoFixturesState::Loading, _) => html! {
            <div class="dashboard-body rail-top demo-dashboard-body">
                <p class="demo-status">{ "Loading message catalog…" }</p>
            </div>
        },
        (DemoFixturesState::Error(err), _) => html! {
            <div class="dashboard-body rail-top demo-dashboard-body">
                <p class="demo-status" role="alert">{ err }</p>
            </div>
        },
        (DemoFixturesState::Ready(_), None) => html! {
            <div class="dashboard-body rail-top demo-dashboard-body">
                <p class="demo-status">{ "No demo scenarios available." }</p>
            </div>
        },
        (DemoFixturesState::Ready(_), Some(scenario)) => {
            let sessions: Vec<PortalSession> = scenarios
                .iter()
                .map(|s| PortalSession::new(portal.clone(), s.session.clone()))
                .collect();
            let connected_sessions: HashSet<SessionKey> = sessions.iter().map(|s| s.key).collect();
            let awaiting_sessions: HashSet<SessionKey> = sessions
                .iter()
                .filter(|s| s.info.session_name.contains("Review"))
                .map(|s| s.key)
                .collect();
            let hidden_sessions = HashSet::new();
            let rendered_messages = scenario
                .messages
                .iter()
                .take(shown)
                .map(|message| {
                    crate::components::renderers::message::RenderedMessage::new(
                        message.content.clone(),
                        Some(message.meta.clone()),
                    )
                })
                .collect::<Vec<_>>();
            let groups = group_messages(
                &rendered_messages,
                scenario.session.agent_type,
                Some(current_user_id.as_str()),
            );

            html! {
                <div class="dashboard-body rail-top demo-dashboard-body">
                    <SessionRail
                        sessions={sessions}
                        focused_index={focused_index_value}
                        awaiting_sessions={awaiting_sessions}
                        hidden_sessions={hidden_sessions}
                        inactive_hidden={false}
                        group_by_host={true}
                        connected_sessions={connected_sessions}
                        nav_mode={false}
                        activity_timestamps={ActivityRef::default()}
                        broadcasts={BroadcastRef::default()}
                        rail_position={RailPosition::Top}
                        server_version={"demo".to_string()}
                        on_select={on_select.clone()}
                        on_leave={Callback::from(|_: SessionKey| {})}
                        on_delete={Callback::from(|_: SessionKey| {})}
                        on_toggle_hidden={Callback::from(|_: SessionKey| {})}
                        on_toggle_inactive_hidden={Callback::from(|_: MouseEvent| {})}
                        on_stop={Callback::from(|_: SessionKey| {})}
                        on_toggle_pause={Callback::from(|_: (SessionKey, bool)| {})}
                    />

                    <div class="session-views-container demo-session-views">
                        <div class="session-view-wrapper focused">
                            <section class="session-view focused demo-session-view">
                                <div class="session-view-header">
                                    <span class="session-name">{ &scenario.session.session_name }</span>
                                    <span class="session-hostname">{ &scenario.session.hostname }</span>
                                    <span class="session-path">{ &scenario.session.working_directory }</span>
                                    <span class="session-launcher-version">{ "launcher vdemo" }</span>
                                    <span class="status connected">{ "active" }</span>
                                </div>

                                <div class="session-view-scroll-area">
                                    <div class="session-view-messages" ref={messages_ref}>
                                        { for groups.into_iter().enumerate().map(|(i, group)| {
                                            let key = group.key(i);
                                            html! {
                                                <MessageGroupRenderer
                                                    {key}
                                                    group={std::rc::Rc::new(group)}
                                                    session_id={scenario.session.id}
                                                    agent_type={scenario.session.agent_type}
                                                    model={scenario.session.last_model.clone()}
                                                    current_user_id={Some(current_user_id.clone())}
                                                    continuation_statuses={std::rc::Rc::new(HashMap::<Uuid, String>::new())}
                                                    on_schedule_continuation={Callback::from(|_: Uuid| {})}
                                                />
                                            }
                                        })}
                                    </div>
                                </div>

                                <div class="session-view-input demo-input-preview">
                                    <span class="input-prompt">{ "demo" }</span>
                                    <textarea
                                        class="message-input"
                                        value="Fixture input is disabled; this page replays canned backend events."
                                        disabled=true
                                    />
                                    <button class="send-button" disabled=true>{ "Send" }</button>
                                </div>
                            </section>
                        </div>
                    </div>
                </div>
            }
        }
    };

    html! {
        <main class="focus-flow-container demo-portal-page">
            <header class="focus-flow-header demo-portal-header">
                <h1>{ "Message catalog" }</h1>
                <div class="header-actions">
                    if let Some(scenario) = active_scenario {
                        <label for="catalog-session">{ "Session" }</label>
                        <select id="catalog-session" onchange={{
                            let on_select = on_select.clone();
                            Callback::from(move |event: Event| {
                                let select: web_sys::HtmlSelectElement = event.target_unchecked_into();
                                if let Ok(index) = select.value().parse::<usize>() {
                                    on_select.emit(index);
                                }
                            })
                        }}>
                            { for scenarios.iter().enumerate().map(|(index, item)| html! {
                                <option value={index.to_string()} selected={index == focused_index_value}>
                                    { &item.session.session_name }
                                </option>
                            }) }
                        </select>
                        <button class="header-button" type="button" onclick={{
                            let playing = playing.clone();
                            Callback::from(move |_| playing.set(!*playing))
                        }}>{ if *playing { "Show all" } else { "Play events" } }</button>
                        <span class="demo-playback-chip">{ format!("{}/{} events", shown, scenario.messages.len()) }</span>
                    }
                    <a class="header-button" href="/dashboard">{ "Live Portal" }</a>
                </div>
            </header>
            { body }
        </main>
    }
}

fn current_user_uuid() -> Uuid {
    Uuid::from_u128(0x10000000000040008000000000000001)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::renderers::codex::CodexEvent;
    use shared::{AgentType, MessageSource};

    fn demo_scenarios() -> Vec<DemoScenario> {
        serde_json::from_str(include_str!("../../assets/demo-fixtures.json"))
            .expect("frontend/assets/demo-fixtures.json should parse as Vec<DemoScenario>")
    }

    /// Regression: the timer used to read a stale snapshot of the counts, so
    /// playback reached two events and stopped. Every tick must build on the
    /// previous one, run to completion, and then loop.
    #[test]
    fn playback_advances_every_tick_then_loops() {
        let mut state = Rc::new(Playback::start(vec![4, 2]));
        let mut seen = Vec::new();
        for _ in 0..5 {
            state = state.reduce(PlaybackAction::Tick);
            seen.push(state.counts.clone());
        }
        assert_eq!(
            seen,
            vec![vec![2, 2], vec![3, 2], vec![4, 2], vec![1, 1], vec![2, 2]]
        );
    }

    #[test]
    fn demo_fixtures_parse_through_real_renderer_shapes() {
        let scenarios = demo_scenarios();
        assert!(!scenarios.is_empty(), "demo fixtures should not be empty");
        for scenario in scenarios {
            let current_user_id = current_user_uuid().to_string();
            let rendered = scenario
                .messages
                .iter()
                .map(|message| {
                    crate::components::renderers::message::RenderedMessage::new(
                        message.content.clone(),
                        Some(message.meta.clone()),
                    )
                })
                .collect::<Vec<_>>();
            let groups = group_messages(
                &rendered,
                scenario.session.agent_type,
                Some(current_user_id.as_str()),
            );
            assert!(
                !groups.is_empty(),
                "demo scenario {} should produce renderable groups",
                scenario.session.session_name
            );

            for message in &scenario.messages {
                if matches!(
                    message.meta.source,
                    Some(MessageSource::Agent { .. }) | Some(MessageSource::Portal)
                ) {
                    continue;
                }
                let value = match serde_json::from_str::<serde_json::Value>(&message.content) {
                    Ok(value) => value,
                    Err(err) => panic!("demo fixture message should be JSON: {err}"),
                };
                let message_type = value
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();

                match scenario.session.agent_type {
                    AgentType::Claude
                        if matches!(message_type, "assistant" | "result")
                            || (message_type == "user" && value.get("message").is_some()) =>
                    {
                        if let Err(err) = crate::claude_adapter::decode_output(value) {
                            panic!("Claude demo fixture should parse as ClaudeOutput: {err}");
                        }
                    }
                    AgentType::Codex if message_type != "user" => {
                        if let Err(err) = serde_json::from_value::<CodexEvent>(value) {
                            panic!("Codex demo fixture should parse as CodexEvent: {err}");
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
