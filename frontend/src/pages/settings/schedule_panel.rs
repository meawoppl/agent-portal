//! Settings ▸ Schedule: a local-time calendar of enabled firings in the next 72 hours.

use std::{
    collections::{BTreeMap, HashSet},
    rc::Rc,
};

use futures_util::future::join_all;
use shared::api::{
    ScheduledRunOutcome, ScheduledTaskInfo, ScheduledTaskListResponse, ScheduledTaskOccurrence,
    ScheduledTaskRun, ScheduledTaskRunsResponse, UpcomingScheduledTasksResponse,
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
    cursor.set_hours(0);
    cursor.set_minutes(0);
    cursor.set_seconds(0);
    cursor.set_milliseconds(0);
    let end = local_date(&data.ends_at).get_time();
    let mut days = Vec::new();
    while cursor.get_time() <= end {
        days.push((day_key(&cursor), day_label(&cursor)));
        cursor.set_date(cursor.get_date() + 1);
    }
    days
}

const VISIBLE_HOUR_EVENTS: usize = 2;

fn hour_label(hour: u32) -> String {
    let display = (hour + 11) % 12 + 1;
    let period = if hour < 12 { "AM" } else { "PM" };
    format!("{display} {period}")
}

fn calendar_event(occurrence: &ScheduledTaskOccurrence) -> Html {
    let time = time_label(&occurrence.scheduled_for);
    let details = format!(
        "{time} · {} · {} · {}",
        occurrence.task_name,
        occurrence.agent_type.as_str(),
        occurrence.hostname
    );
    html! {
        <details class={classes!("schedule-event", format!("agent-{}", occurrence.agent_type.as_str()))}>
            <summary title={details}>
                <time datetime={occurrence.scheduled_for.clone()}>{ time }</time>
                <span>{ &occurrence.task_name }</span>
            </summary>
            <div class="schedule-event-metadata">{ format!("{} · {}", occurrence.agent_type.as_str(), occurrence.hostname) }</div>
        </details>
    }
}

#[derive(Properties, PartialEq)]
struct CalendarProps {
    data: Rc<UpcomingScheduledTasksResponse>,
}

#[function_component(Calendar)]
fn calendar(props: &CalendarProps) -> Html {
    let data = &props.data;
    let start = local_date(&data.starts_at);
    let today = day_key(&start);
    let first_hour = start.get_hours();
    let days = calendar_days(data);
    let viewport = use_node_ref();
    let current_row = use_node_ref();
    let heading = use_node_ref();
    {
        let (viewport, current_row, heading) =
            (viewport.clone(), current_row.clone(), heading.clone());
        use_effect_with(data.starts_at.clone(), move |_| {
            if let (Some(viewport), Some(row), Some(heading)) = (
                viewport.cast::<web_sys::HtmlElement>(),
                current_row.cast::<web_sys::HtmlElement>(),
                heading.cast::<web_sys::HtmlElement>(),
            ) {
                let offset = row.get_bounding_client_rect().top()
                    - viewport.get_bounding_client_rect().top()
                    - f64::from(heading.offset_height());
                viewport.set_scroll_top(viewport.scroll_top() + offset.round() as i32);
            }
        });
    }

    let visible = use_state(HashSet::<uuid::Uuid>::new);
    let frequent: HashSet<_> = data
        .schedules
        .iter()
        .filter(|(_, (expr, _))| crate::components::cron_describe::hourly_or_more(expr))
        .map(|(id, _)| *id)
        .collect();
    let mut series = BTreeMap::new();
    let mut slots: BTreeMap<_, Vec<&ScheduledTaskOccurrence>> = BTreeMap::new();
    for occurrence in &data.occurrences {
        if frequent.contains(&occurrence.task_id) {
            series
                .entry((&occurrence.task_name, occurrence.task_id))
                .or_insert(occurrence);
            if !visible.contains(&occurrence.task_id) {
                continue;
            }
        }
        let date = local_date(&occurrence.scheduled_for);
        slots
            .entry((day_key(&date), date.get_hours()))
            .or_default()
            .push(occurrence);
    }

    html! {
        <>
        if !series.is_empty() {
            <details class="schedule-frequent">
                <summary>{format!("Hourly or more often ({})", series.len())}</summary>
                <p>{"These tasks repeat throughout their scheduled hours. Select a task to show its runs on the calendar."}</p>
                {for series.into_iter().map(|((name, id), first)| {
                    let (expr, zone) = &data.schedules[&id];
                    let description = crate::components::cron_describe::describe(expr).unwrap_or_else(|| expr.clone());
                    let visible = visible.clone();
                    let checked = visible.contains(&id);
                    let onchange = Callback::from(move |_| {
                        let mut updated = (*visible).clone();
                        if !updated.remove(&id) { updated.insert(id); }
                        visible.set(updated);
                    });
                    html! {
                        <label key={id.to_string()}>
                            <input type="checkbox" {checked} {onchange}/>
                            <span><strong>{name}</strong>{" · "}{&first.hostname}<br/>{description}{" · "}{zone}</span>
                        </label>
                    }
                })}
            </details>
        }
        <div class="schedule-calendar" ref={viewport} tabindex="0" role="region" aria-label="Upcoming schedule">
            <table class="schedule-time-grid" aria-label="Scheduled task firings for the next 72 hours">
                <thead ref={heading}>
                    <tr>
                        <th scope="col" class="schedule-hour-label">{ "Local time" }</th>
                        { for days.iter().map(|(key, label)| html! {
                            <th scope="col" key={key.clone()} class={classes!((key == &today).then_some("is-today"))}>
                                if key == &today {
                                    <span class="schedule-today-label">{ "Today" }</span>
                                }
                                { label }
                            </th>
                        }) }
                    </tr>
                </thead>
                <tbody>
                    { for (0..24).map(|hour| html! {
                        <tr key={hour.to_string()} ref={if hour == first_hour { current_row.clone() } else { NodeRef::default() }}>
                            <th scope="row" class="schedule-hour-label">{ hour_label(hour) }</th>
                            { for days.iter().map(|(key, label)| {
                                let events = slots.get(&(key.clone(), hour)).map_or(&[][..], Vec::as_slice);
                                html! {
                                    <td key={key.clone()} class={classes!((key == &today && hour == first_hour).then_some("schedule-current-hour"))}>
                                        <div class="schedule-hour-events">
                                            { for events.iter().take(VISIBLE_HOUR_EVENTS).map(|event| calendar_event(event)) }
                                            if events.len() > VISIBLE_HOUR_EVENTS {
                                                <details class="schedule-hour-overflow">
                                                    <summary aria-label={format!("{} more runs on {label} at {}", events.len() - VISIBLE_HOUR_EVENTS, hour_label(hour))}>
                                                        { format!("+{} more", events.len() - VISIBLE_HOUR_EVENTS) }
                                                    </summary>
                                                    { for events.iter().skip(VISIBLE_HOUR_EVENTS).map(|event| calendar_event(event)) }
                                                </details>
                                            }
                                        </div>
                                    </td>
                                }
                            }) }
                        </tr>
                    }) }
                </tbody>
            </table>
        </div>
        </>
    }
}

fn run_cells(run: &ScheduledTaskRun) -> Html {
    let started = local_date(&run.started_at);
    let label = format!("{} · {}", day_label(&started), time_label(&run.started_at));
    // Runs have no rail pill, so this is the way back to them: the archived
    // transcript once the sweep has it, the live dashboard view before that.
    let link = if run.session_removed {
        Html::default()
    } else if run.archived {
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
                } else if let Some(outcome) = run.outcome {
                    { run_status(outcome, run.reported_success) }
                } else {
                    { "Outcome unavailable" }
                }
                if let Some(duration) = run.duration_secs {
                    <span class="schedule-run-host">
                        { format!("{}m {:02}s", duration / 60, duration % 60) }
                        if let Some(turns) = run.turns {
                            { format!(" · {turns} {}", if turns == 1 { "turn" } else { "turns" }) }
                        }
                    </span>
                }
            </td>
            <td>
                { link }
                if let Some(summary) = &run.report_summary {
                    <details>
                        <summary>{ "Run report" }</summary>
                        <span style="white-space: pre-wrap; overflow-wrap: anywhere;">{ summary }</span>
                    </details>
                }
            </td>
        </>
    }
}

fn run_status(outcome: ScheduledRunOutcome, reported_success: Option<bool>) -> Html {
    let (label, class) = match (outcome, reported_success) {
        (ScheduledRunOutcome::Finished, Some(true)) => ("Succeeded", ""),
        (ScheduledRunOutcome::Errored, Some(false)) => ("Reported failure", "settings-error"),
        (ScheduledRunOutcome::MissingReport, _) => ("Missing report", "settings-error"),
        (ScheduledRunOutcome::Finished, _) => ("Finished", ""),
        (ScheduledRunOutcome::TimedOut, _) => ("Timed out", "schedule-run-awaiting"),
        (ScheduledRunOutcome::Errored, _) => ("Errored", "settings-error"),
        (ScheduledRunOutcome::Crashed, _) => ("Crashed", "settings-error"),
        (ScheduledRunOutcome::Cancelled, _) => ("Cancelled", ""),
        (ScheduledRunOutcome::Unknown, _) => ("Unknown outcome", ""),
    };
    html! { <span class={class}>{ label }</span> }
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
    let mut repeated_timeouts = HashSet::new();
    for (task, runs) in tasks {
        match runs {
            Ok(runs) if !runs.is_empty() => {
                let latest_finished: Vec<_> = runs
                    .iter()
                    .filter(|run| run.ended_at.is_some())
                    .take(3)
                    .collect();
                if latest_finished.len() == 3
                    && latest_finished
                        .iter()
                        .all(|run| run.outcome == Some(ScheduledRunOutcome::TimedOut))
                {
                    repeated_timeouts.insert(task.id);
                }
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
                        <tr key={format!("{}:{}", task.id, run.map(|run| run.run_id.unwrap_or(run.session_id)).unwrap_or_default())}>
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
                                    if repeated_timeouts.contains(&task.id) {
                                        <span class={classes!("schedule-run-host", "schedule-run-awaiting")}>
                                            { "Last three runs timed out" }
                                        </span>
                                    }
                                    if let Some(missed) = &task.missed_fire_at {
                                        <span class={classes!("schedule-run-host", "schedule-run-awaiting")}
                                            title={format!("Expected {} · {}", day_label(&local_date(missed)), time_label(missed))}>
                                            { "Overdue" }
                                        </span>
                                    }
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
    let schedule = use_state(|| None::<Rc<UpcomingScheduledTasksResponse>>);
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
                    Ok(data) => {
                        error.set(None);
                        schedule.set(Some(Rc::new(data)));
                    }
                    Err(err) => error.set(Some(err.to_string())),
                }
            });
            || ()
        });
    }

    let content = if let Some(error) = &*error {
        html! { <p class="settings-error">{ format!("Could not load the schedule: {error}") }</p> }
    } else if let Some(data) = &*schedule {
        html! {
            <>
                if data.truncated {
                    <p class="schedule-warning">
                        { "This schedule is unusually dense; showing the first 10,000 firings." }
                    </p>
                }
                <Calendar data={data.clone()} />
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
                    { "Enabled task runs over the next 72 hours." }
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
