use crate::components::{load_voice_hold_open, save_voice_hold_open};
use crate::pages::dashboard::{
    load_group_by_host, load_nav_mode_shortcut, load_pill_width, load_rail_position,
    load_reading_width, load_side_rail_width, load_vim_mode, load_working_groups_enabled,
    save_group_by_host, save_nav_mode_shortcut, save_pill_width, save_rail_position,
    save_reading_width, save_side_rail_width, save_vim_mode, save_working_groups_enabled,
    NavModeShortcut, RailPosition, COMPACT_PILL_WIDTH, FULL_READING_WIDTH, MAX_SIDE_RAIL_WIDTH,
    MIN_READING_WIDTH, MIN_SIDE_RAIL_WIDTH, ORIGINAL_PILL_WIDTH,
};
use yew::prelude::*;

const ALL_POSITIONS: &[(RailPosition, &str)] = &[
    (RailPosition::Top, "Top"),
    (RailPosition::Bottom, "Bottom"),
    (RailPosition::Left, "Left"),
    (RailPosition::Right, "Right"),
];

#[function_component(AppearancePanel)]
pub fn appearance_panel() -> Html {
    let waiting_highlight = use_state(crate::pages::dashboard::load_waiting_highlight);
    let on_toggle_waiting_highlight = {
        let waiting_highlight = waiting_highlight.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let enabled = input.checked();
            crate::pages::dashboard::save_waiting_highlight(enabled);
            waiting_highlight.set(enabled);
        })
    };
    let pulse = use_state(crate::pages::dashboard::load_working_pulse);
    let on_pulse = {
        let pulse = pulse.clone();
        Callback::from(move |event: InputEvent| {
            let input: web_sys::HtmlInputElement = event.target_unchecked_into();
            if let Ok(value) = input.value().parse::<u8>() {
                crate::pages::dashboard::save_working_pulse(value);
                pulse.set(value);
            }
        })
    };
    let position = use_state(load_rail_position);
    let pill_width = use_state(load_pill_width);
    let on_pill_width = {
        let pill_width = pill_width.clone();
        Callback::from(move |e: InputEvent| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            if let Ok(width) = input.value().parse::<u16>() {
                let width = width.clamp(COMPACT_PILL_WIDTH, ORIGINAL_PILL_WIDTH);
                save_pill_width(width);
                pill_width.set(width);
            }
        })
    };
    let side_rail_width = use_state(load_side_rail_width);
    let on_side_rail_width = {
        let side_rail_width = side_rail_width.clone();
        Callback::from(move |e: InputEvent| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            if let Ok(width) = input.value().parse::<u16>() {
                let width = width.clamp(MIN_SIDE_RAIL_WIDTH, MAX_SIDE_RAIL_WIDTH);
                save_side_rail_width(width);
                side_rail_width.set(width);
            }
        })
    };
    let reading_width = use_state(load_reading_width);
    let on_reading_width = {
        let reading_width = reading_width.clone();
        Callback::from(move |e: InputEvent| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            if let Ok(width) = input.value().parse::<u16>() {
                let width = width.clamp(MIN_READING_WIDTH, FULL_READING_WIDTH);
                save_reading_width(width);
                reading_width.set(width);
            }
        })
    };
    let reading_width_label = if *reading_width >= FULL_READING_WIDTH {
        "Full width".to_string()
    } else {
        format!("{} px", *reading_width)
    };
    let vim_enabled = use_state(load_vim_mode);
    let nav_mode_shortcut = use_state(load_nav_mode_shortcut);
    let on_nav_mode_shortcut = {
        let nav_mode_shortcut = nav_mode_shortcut.clone();
        Callback::from(move |e: Event| {
            let select: web_sys::HtmlSelectElement = e.target_unchecked_into();
            if let Some(shortcut) = NavModeShortcut::from_str(&select.value()) {
                save_nav_mode_shortcut(shortcut);
                nav_mode_shortcut.set(shortcut);
            }
        })
    };
    let group_by_host = use_state(load_group_by_host);
    let voice_hold_open = use_state(load_voice_hold_open);

    let on_toggle_group_by_host = {
        let group_by_host = group_by_host.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let enabled = input.checked();
            save_group_by_host(enabled);
            group_by_host.set(enabled);
        })
    };

    let on_toggle_voice_hold_open = {
        let voice_hold_open = voice_hold_open.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let enabled = input.checked();
            save_voice_hold_open(enabled);
            voice_hold_open.set(enabled);
        })
    };

    let working_groups = use_state(load_working_groups_enabled);
    let on_toggle_working_groups = {
        let working_groups = working_groups.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let enabled = input.checked();
            save_working_groups_enabled(enabled);
            working_groups.set(enabled);
        })
    };

    let on_toggle_vim = {
        let vim_enabled = vim_enabled.clone();
        Callback::from(move |e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            let enabled = input.checked();
            save_vim_mode(enabled);
            vim_enabled.set(enabled);
        })
    };

    html! {
        <div class="section-stack">
        <section class="section-stack">
            <div class="section-header">
                <h2>{ "Appearance" }</h2>
                <p class="section-description">
                    { "Layout preferences. Saved in this browser." }
                </p>
            </div>

            <div class="appearance-setting">
                <h3>{ "Session pill menu" }</h3>
                <p class="setting-description">
                    { "Pick where the session pill rail sits on the dashboard." }
                </p>
                <div class="orientation-choices">
                    { for ALL_POSITIONS.iter().copied().map(|(pos, label)| {
                        let active = *position == pos;
                        let position_setter = position.clone();
                        let on_click = Callback::from(move |_: MouseEvent| {
                            save_rail_position(pos);
                            position_setter.set(pos);
                        });
                        html! {
                            <button
                                key={pos.as_str()}
                                class={classes!("orientation-choice", active.then_some("active"))}
                                onclick={on_click}
                            >
                                <div class={classes!("orientation-preview", pos.as_str())}>
                                    { preview_inner(pos) }
                                </div>
                                <span class="orientation-label">{ label }</span>
                            </button>
                        }
                    })}
                </div>
            </div>

            <div class="appearance-setting">
                <h3><label for="session-pill-width">{ "Session pill size" }</label></h3>
                <p class="setting-description" id="session-pill-width-help">
                    { "Choose how small top and bottom tabs can shrink. Compact fits more sessions; original keeps the full width. Side rails use the side rail width below." }
                </p>
                <div class="pill-size-control">
                    <input id="session-pill-width" type="range"
                        min={COMPACT_PILL_WIDTH.to_string()} max={ORIGINAL_PILL_WIDTH.to_string()}
                        step="1" value={pill_width.to_string()} oninput={on_pill_width}
                        aria-describedby="session-pill-width-help"
                        aria-valuetext={format!("{} pixels minimum", *pill_width)} />
                    <div class="pill-size-labels">
                        <span>{ "Compact" }</span>
                        <output for="session-pill-width">{ format!("{} px", *pill_width) }</output>
                        <span>{ "Original" }</span>
                    </div>
                    <div class="pill-size-preview" aria-hidden="true">
                        <span style={format!("width: {}px", *pill_width)}>{ "My session" }</span>
                    </div>
                </div>
            </div>

            <div class="appearance-setting">
                <h3><label for="working-pulse">{ "Working session pulse" }</label></h3>
                <p class="setting-description" id="working-pulse-help">{ "Pulse a session or group while an agent is working. Set to zero to turn it off." }</p>
                <div class="pill-size-control">
                    <input type="range" id="working-pulse" min="0" max="100" step="1" value={pulse.to_string()} oninput={on_pulse} aria-describedby="working-pulse-help"/>
                    <div class="pill-size-labels"><span>{"Off"}</span><output for="working-pulse">{format!("{}%", *pulse)}</output><span>{"Strong"}</span></div>
                    <div class="pill-size-preview" aria-hidden="true" style={crate::pages::dashboard::working_pulse_style(*pulse)}><span class="session-working">{"Working session"}</span></div>
                </div>
            </div>

            <div class="appearance-setting">
                <h3>{ "Highlight sessions waiting for you" }</h3>
                <p class="setting-description">
                    { "Outline a session in red when its agent has finished and is waiting for you. Off by default." }
                </p>
                <label class="toggle-label">
                    <input
                        type="checkbox"
                        checked={*waiting_highlight}
                        onchange={on_toggle_waiting_highlight}
                    />
                    <span>{ if *waiting_highlight { "Enabled" } else { "Disabled" } }</span>
                </label>
            </div>

            <div class="appearance-setting">
                <h3><label for="side-rail-width">{ "Side rail width" }</label></h3>
                <p class="setting-description" id="side-rail-width-help">
                    { "How wide the session rail is when it sits on the left or right." }
                </p>
                <div class="pill-size-control">
                    <input id="side-rail-width" type="range"
                        min={MIN_SIDE_RAIL_WIDTH.to_string()} max={MAX_SIDE_RAIL_WIDTH.to_string()}
                        step="10" value={side_rail_width.to_string()} oninput={on_side_rail_width}
                        aria-describedby="side-rail-width-help"
                        aria-valuetext={format!("{} pixels", *side_rail_width)} />
                    <div class="pill-size-labels">
                        <span>{ "Narrow" }</span>
                        <output for="side-rail-width">{ format!("{} px", *side_rail_width) }</output>
                        <span>{ "Wide" }</span>
                    </div>
                </div>
            </div>

            <div class="appearance-setting">
                <h3><label for="reading-width">{ "Reading width" }</label></h3>
                <p class="setting-description" id="reading-width-help">
                    { "The widest the transcript gets. Narrower is easier to read; full width fits long commands and tool output." }
                </p>
                <div class="pill-size-control">
                    <input id="reading-width" type="range"
                        min={MIN_READING_WIDTH.to_string()} max={FULL_READING_WIDTH.to_string()}
                        step="20" value={reading_width.to_string()} oninput={on_reading_width}
                        aria-describedby="reading-width-help"
                        aria-valuetext={reading_width_label.clone()} />
                    <div class="pill-size-labels">
                        <span>{ "Narrow" }</span>
                        <output for="reading-width">{ reading_width_label }</output>
                        <span>{ "Full" }</span>
                    </div>
                </div>
            </div>

            <div class="appearance-setting">
                <h3>{ "Group session rail by host" }</h3>
                <p class="setting-description">
                    { "Split the session rail into sections by the machine each \
                       session runs on. Sections are ordered alphabetically by \
                       hostname; sessions with no hostname group under \
                       \"unknown host\". Off by default." }
                </p>
                <label class="toggle-label">
                    <input
                        type="checkbox"
                        checked={*group_by_host}
                        onchange={on_toggle_group_by_host}
                    />
                    <span>{ if *group_by_host { "Enabled" } else { "Disabled" } }</span>
                </label>
            </div>

            <div class="appearance-setting">
                <h3>{ "Working groups" }</h3>
                <p class="setting-description">
                    { "Open working groups from the session rail or the mobile Sessions sheet. \
                       Each group shows its lead conversation and worker cards. \
                       On desktop, use Edit groups beside Launch Session to manage membership." }
                </p>
                <label class="toggle-label">
                    <input
                        type="checkbox"
                        checked={*working_groups}
                        onchange={on_toggle_working_groups}
                    />
                    <span>{ if *working_groups { "Enabled" } else { "Disabled" } }</span>
                </label>
            </div>

            <div class="appearance-setting">
                <h3><label for="nav-mode-shortcut">{ "Nav mode shortcut" }</label></h3>
                <p class="setting-description" id="nav-mode-shortcut-help">
                    { "The key combination that enters and leaves nav mode. \
                       Ctrl+K is also delete-to-end-of-line in macOS and \
                       emacs-style text fields; choose Cmd+K or Alt/Option+K \
                       to keep it for editing. Takes effect immediately." }
                </p>
                <select
                    id="nav-mode-shortcut"
                    aria-describedby="nav-mode-shortcut-help"
                    onchange={on_nav_mode_shortcut}
                >
                    { for NavModeShortcut::ALL.into_iter().map(|shortcut| html! {
                        <option
                            value={shortcut.as_str()}
                            selected={*nav_mode_shortcut == shortcut}
                        >
                            { shortcut.label() }
                        </option>
                    }) }
                </select>
            </div>

            <div class="appearance-setting">
                <h3>{ "Message input: vim mode" }</h3>
                <p class="setting-description">
                    { "Modal (vim-like) editing in the message box: NORMAL/INSERT \
                       modes with h j k l, w b, 0 $, i a o O, x, dd, dw, and Esc. \
                       Starts in INSERT so the box still types normally. Takes \
                       effect on newly opened sessions or after reload." }
                </p>
                <label class="toggle-label">
                    <input
                        type="checkbox"
                        checked={*vim_enabled}
                        onchange={on_toggle_vim}
                    />
                    <span>{ if *vim_enabled { "Enabled" } else { "Disabled" } }</span>
                </label>
            </div>

            <div class="appearance-setting">
                <h3>{ "Voice input: hold mic open" }</h3>
                <p class="setting-description">
                    { "By default the browser stops listening after a short pause                        in speech, and that silence gap is not adjustable. Enable                        this to keep the mic open across pauses — dictation                        continues until you tap the mic again (or 5 minutes                        elapse). Applies to browser speech recognition;                        server-side transcription already records until tapped.                        Takes effect on the next recording." }
                </p>
                <label class="toggle-label">
                    <input
                        type="checkbox"
                        checked={*voice_hold_open}
                        onchange={on_toggle_voice_hold_open}
                    />
                    <span>{ if *voice_hold_open { "Enabled" } else { "Disabled" } }</span>
                </label>
            </div>
        </section>
        <super::health_timer_panel::HealthTimerPanel />
        </div>
    }
}

/// Schematic preview inside each choice button — a tiny mockup of the
/// dashboard showing where the rail (accent stripe) sits relative to
/// the message body (hatched pattern).
fn preview_inner(pos: RailPosition) -> Html {
    let rail_class = match pos {
        RailPosition::Top | RailPosition::Bottom => "preview-rail-h",
        RailPosition::Left | RailPosition::Right => "preview-rail-v",
    };
    html! {
        <>
            <div class={rail_class}></div>
            <div class="preview-body"></div>
        </>
    }
}
