//! Settings ▸ Schedule: a local-time calendar of enabled firings in the next 72 hours.

use std::collections::{BTreeMap, HashSet};

use futures_util::future::join_all;
use shared::api::{
    ScheduledTaskInfo, ScheduledTaskListResponse, ScheduledTaskOccurrence, ScheduledTaskRun,
    ScheduledTaskRunsResponse, UpcomingScheduledTasksResponse,
};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;
use yew_router::prelude::Link;

use crate::components::ScheduleDialog;
use crate::utils::{self, On401};
use crate::Route;

/// Runs shown per task; the endpoint returns up to 50.
const RUNS_PER_TASK: usize = 10;

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn local_date(iso: &str) -> js_sys::Date {
    js_sys::Date::new(&wasm_bindgen::JsValue::from_str(iso))
}

fn day_key(date: &js_sys::Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.get_full_year(),
        date.get_month() + 1,
        date.get_date()
    )
}

fn day_label(date: &js_sys::Date) -> String {
    let weekday = WEEKDAYS.get(date.get_day() as usize).copied().unwrap_or("");
    let month = MONTHS.get(date.get_month() as usize).copied().unwrap_or("");
    format!("{weekday}, {month} {}", date.get_date())
}

fn time_label(iso: &str) -> String {
    let date = local_date(iso);
    let hour = date.get_hours();
    let (display_hour, suffix) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    format!("{display_hour}:{:02} {suffix}", date.get_minutes())
}

fn calendar_days(data: &UpcomingScheduledTasksResponse) -> Vec<(String, String)> {
    let cursor = local_date(&data.starts_at);
    let end = local_date(&data.ends_at).get_time();
    let mut days = Vec::new();
    while cursor.get_time() <= end {
        days.push((day_key(&cursor), day_label(&cursor)));
        cursor.set_date(cursor.get_date() + 1);
    }
    days
}

fn run_cells(run: &ScheduledTaskRun) -> Html {
    let started = local_date(&run.started_at);
    let label = format!("{} · {}", day_label(&started), time_label(&run.started_at));
    // Runs have no rail pill, so this is the way back to them: the archived
    // transcript once the sweep has it, the live dashboard view before that.
    let link = if run.archived {
        html! {
            <Link<Route> to={Route::HistorySession {
                user: run.user_id.to_string(),
                session: run.session_id.to_string(),
            }}>{ "View log" }</Link<Route>>
        }
    } else {
        html! {
            <a href={format!("/dashboard?session={}", run.session_id)}>{ "Open session" }</a>
        }
    };
    html! {
        <>
            <td><time datetime={run.started_at.clone()}>{ label }</time></td>
            <td>
                if run.awaiting_permission {
                    <span class="schedule-run-awaiting">{ "Waiting for approval" }</span>
                } else if run.active {
                    <span class="schedule-run-live">{ "Running" }</span>
                } else {
                    { "Finished" }
                }
            </td>
            <td>{ link }</td>
        </>
    }
}

#[derive(Properties, PartialEq)]
struct RunNowProps {
    task_id: uuid::Uuid,
    enabled: bool,
}

#[function_component(RunNow)]
fn run_now(props: &RunNowProps) -> Html {
    let pending = use_state(|| false);
    let result = use_state(|| None::<Result<(), String>>);
    let onclick = {
        let pending = pending.clone();
        let result = result.clone();
        let id = props.task_id;
        Callback::from(move |_| {
            pending.set(true);
            result.set(None);
            let (pending, result) = (pending.clone(), result.clone());
            spawn_local(async move {
                let response = gloo_net::http::Request::post(&utils::api_url(&format!(
                    "/api/scheduled-tasks/{id}/run-now"
                )))
                .header("Accept", "application/json")
                .send()
                .await;
                let outcome = match response {
                    Ok(response) if response.ok() => Ok(()),
                    Ok(response) => Err(utils::error_body(response).await),
                    Err(error) => Err(error.to_string()),
                };
                result.set(Some(outcome));
                pending.set(false);
            });
        })
    };
    html! {
        <div class="schedule-run-now">
            <button type="button" class="sched-btn" disabled={!props.enabled || *pending}
                title={if props.enabled { "Run once now" } else { "Enable the task to run it" }}
                {onclick}>{ if *pending { "Requesting…" } else { "Run now" } }</button>
            { match &*result {
                Some(Ok(())) => html! { <span role="status">{ "Run requested" }</span> },
                Some(Err(error)) => html! { <span class="settings-error" role="alert">{ error }</span> },
                None => Html::default(),
            } }
        </div>
    }
}

type TaskRuns = (ScheduledTaskInfo, Result<Vec<ScheduledTaskRun>, String>);

#[derive(Properties, PartialEq)]
struct RecentRunsProps {
    refresh: u32,
}

/// Past runs of each scheduled task, linking to their logs.
#[function_component(RecentRuns)]
fn recent_runs(props: &RecentRunsProps) -> Html {
    let runs = use_state(|| None::<Result<Vec<TaskRuns>, String>>);
    {
        let runs = runs.clone();
        use_effect_with(props.refresh, move |_| {
            spawn_local(async move {
                let tasks = match utils::fetch_json::<ScheduledTaskListResponse>(
                    "/api/scheduled-tasks",
                    On401::Logout,
                )
                .await
                {
                    Ok(list) => list.tasks,
                    Err(e) => return runs.set(Some(Err(e.to_string()))),
                };
                // One task failing (say, deleted mid-load) costs only its own row.
                let loaded = join_all(tasks.into_iter().map(|task| async move {
                    let task_runs = utils::fetch_json::<ScheduledTaskRunsResponse>(
                        &format!("/api/scheduled-tasks/{}/runs", task.id),
                        On401::Logout,
                    )
                    .await
                    .map(|r| r.runs)
                    .map_err(|e| e.to_string());
                    (task, task_runs)
                }))
                .await;
                runs.set(Some(Ok(loaded)));
            });
            || ()
        });
    }

    let body = match &*runs {
        None => html! { <p class="schedule-day-empty">{ "Loading runs…" }</p> },
        Some(Err(error)) => {
            html! { <p class="settings-error">{ format!("Could not load runs: {error}") }</p> }
        }
        Some(Ok(tasks)) if tasks.is_empty() => {
            html! { <p class="schedule-day-empty">{ "No scheduled tasks yet." }</p> }
        }
        Some(Ok(tasks)) => recent_runs_table(tasks),
    };

    html! {
        <div class="schedule-runs">
            <div class="section-header">
                <h2>{ "Recent Runs" }</h2>
                <p class="section-description">
                    { "Scheduled runs stay out of the session rail. Open a run here; its log moves to History once archived." }
                </p>
            </div>
            { body }
        </div>
    }
}

fn recent_runs_table(tasks: &[TaskRuns]) -> Html {
    let mut rows = Vec::new();
    for (task, runs) in tasks {
        match runs {
            Ok(runs) if !runs.is_empty() => {
                rows.extend(
                    runs.iter()
                        .take(RUNS_PER_TASK)
                        .map(|run| (task, Some(run), None)),
                );
            }
            Ok(_) => rows.push((task, None, None)),
            Err(error) => rows.push((task, None, Some(error))),
        }
    }
    rows.sort_by_key(|(_, run, _)| std::cmp::Reverse(run.map(|run| run.started_at.as_str())));
    let mut task_actions = HashSet::new();
    html! {
        <div class="schedule-runs-table-scroll" role="region" aria-label="Recent scheduled runs" tabindex="0">
            <table class="schedule-runs-table">
                <thead>
                    <tr>
                        <th scope="col">{ "Task" }</th>
                        <th scope="col">{ "Started" }</th>
                        <th scope="col">{ "Status" }</th>
                        <th scope="col">{ "Session" }</th>
                        <th scope="col">{ "Actions" }</th>
                    </tr>
                </thead>
                <tbody>
                    { for rows.into_iter().map(|(task, run, error)| html! {
                        <tr key={format!("{}:{}", task.id, run.map(|run| run.session_id).unwrap_or_default())}>
                            <th scope="row">
                                { &task.fields.name }
                                <span class="schedule-run-host">{ format!("{} · {}", task.fields.launch.agent_type.as_str(), task.hostname) }</span>
                            </th>
                            { if let Some(run) = run {
                                run_cells(run)
                            } else {
                                html! {
                                    <>
                                        <td>{ "—" }</td>
                                        <td>
                                            if let Some(error) = error {
                                                <span class="settings-error">{ format!("Could not load runs: {error}") }</span>
                                            } else {
                                                { "Has not run yet" }
                                            }
                                        </td>
                                        <td></td>
                                    </>
                                }
                            } }
                            <td>
                                if task_actions.insert(task.id) {
                                    <RunNow task_id={task.id} enabled={task.enabled} />
                                }
                            </td>
                        </tr>
                    }) }
                </tbody>
            </table>
        </div>
    }
}

#[function_component(SchedulePanel)]
pub fn schedule_panel() -> Html {
    let schedule = use_state(|| None::<UpcomingScheduledTasksResponse>);
    let error = use_state(|| None::<String>);
    let manage_open = use_state(|| false);
    let refresh = use_state(|| 0_u32);

    {
        let schedule = schedule.clone();
        let error = error.clone();
        use_effect_with(*refresh, move |_| {
            spawn_local(async move {
                match utils::fetch_json::<UpcomingScheduledTasksResponse>(
                    "/api/scheduled-tasks/upcoming",
                    On401::Logout,
                )
                .await
                {
                    Ok(data) => schedule.set(Some(data)),
                    Err(err) => error.set(Some(err.to_string())),
                }
            });
            || ()
        });
    }

    let content = if let Some(error) = &*error {
        html! { <p class="settings-error">{ format!("Could not load the schedule: {error}") }</p> }
    } else if let Some(data) = &*schedule {
        let mut by_day: BTreeMap<String, Vec<&ScheduledTaskOccurrence>> = BTreeMap::new();
        let today = day_key(&js_sys::Date::new_0());
        for occurrence in &data.occurrences {
            by_day
                .entry(day_key(&local_date(&occurrence.scheduled_for)))
                .or_default()
                .push(occurrence);
        }
        html! {
            <>
                if data.truncated {
                    <p class="schedule-warning">
                        { "This schedule is unusually dense; showing the first 10,000 firings." }
                    </p>
                }
                <div class="schedule-calendar" aria-label="Scheduled task firings for the next 72 hours">
                    { for calendar_days(data).into_iter().map(|(key, label)| {
                        let occurrences = by_day.get(&key).cloned().unwrap_or_default();
                        let is_today = key == today;
                        html! {
                            <section class={classes!("schedule-day", is_today.then_some("is-today"))} key={key}>
                                <header class="schedule-day-header">
                                    <h3>{ if is_today { format!("Today · {label}") } else { label } }</h3>
                                    <span>{ format!("{} run{}", occurrences.len(), if occurrences.len() == 1 { "" } else { "s" }) }</span>
                                </header>
                                <div class="schedule-day-events">
                                    if occurrences.is_empty() {
                                        <p class="schedule-day-empty">{ "No runs" }</p>
                                    } else {
                                        { for occurrences.into_iter().map(|occurrence| html! {
                                            <article class={classes!("schedule-event", format!("agent-{}", occurrence.agent_type.as_str()))}>
                                                <time datetime={occurrence.scheduled_for.clone()}>
                                                    { time_label(&occurrence.scheduled_for) }
                                                </time>
                                                <div class="schedule-event-details">
                                                    <strong title={occurrence.task_name.clone()}>{ &occurrence.task_name }</strong>
                                                    <span>{ format!("{} · {}", occurrence.agent_type.as_str(), occurrence.hostname) }</span>
                                                </div>
                                            </article>
                                        }) }
                                    }
                                </div>
                            </section>
                        }
                    }) }
                </div>
            </>
        }
    } else {
        html! {
            <div class="loading">
                <div class="spinner"></div>
                <p>{ "Loading schedule…" }</p>
            </div>
        }
    };

    html! {
        <section class="section-stack schedule-section">
            <div class="section-header">
                <h2>{ "Upcoming Schedule" }</h2>
                <p class="section-description">
                    { "Enabled scheduled-task runs during the next 72 hours, shown in your local time." }
                </p>
                <button class="sched-btn sched-btn-primary" onclick={{
                    let manage_open = manage_open.clone();
                    Callback::from(move |_| manage_open.set(true))
                }}>{ "Manage scheduled tasks" }</button>
            </div>
            { content }
            <RecentRuns refresh={*refresh} />
            if *manage_open {
                <ScheduleDialog session={None::<shared::SessionInfo>} on_close={{
                    let manage_open = manage_open.clone();
                    let refresh = refresh.clone();
                    Callback::from(move |_| {
                        manage_open.set(false);
                        refresh.set((*refresh).wrapping_add(1));
                    })
                }} />
            }
        </section>
    }
}
