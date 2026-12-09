//! Permission dialog components for tool authorization and user questions

use std::collections::{HashMap, HashSet};
use web_sys::{HtmlInputElement, KeyboardEvent};
use yew::prelude::*;

use shared::{AllowedPrompt, ToolInput};

use super::types::{
    format_permission_input, parse_ask_user_question, AskUserQuestionInput, PendingPermission,
    QuestionAnswers,
};

/// Props for the PermissionDialog component
#[derive(Properties, PartialEq)]
pub struct PermissionDialogProps {
    /// The pending permission request to display
    pub permission: PendingPermission,
    pub on_managed_decision: Callback<shared::ClientToServer>,
    pub home_browser: bool,
    /// Currently selected option index (for single-question or standard permissions)
    pub selected: usize,
    /// For multi-select questions: which options are selected (per question)
    /// Key is question index, value is set of selected option indices
    #[prop_or_default]
    pub multi_select_options: HashMap<usize, HashSet<usize>>,
    /// Answers for each question (for multi-question AskUserQuestion)
    /// Key is question index, value is the selected answer
    #[prop_or_default]
    pub question_answers: QuestionAnswers,
    /// Reference to the dialog for focus management
    pub dialog_ref: NodeRef,
    /// Callback when user navigates up
    pub on_select_up: Callback<()>,
    /// Callback when user navigates down
    pub on_select_down: Callback<()>,
    /// Callback when user confirms selection
    pub on_confirm: Callback<()>,
    /// Callback when user selects and confirms an option by index (for click)
    pub on_select_and_confirm: Callback<usize>,
    /// Callback when the user requests submit (button click or Enter). The
    /// handler owns the answer state, so it assembles the answers and runs the
    /// empty-multi-select confirm gate — this is a bare "submit requested"
    /// signal.
    pub on_submit: Callback<()>,
    /// AskUserQuestion: dismiss the questions without answering them.
    #[prop_or_default]
    pub on_skip: Callback<()>,
    /// Callback when user selects an answer for a specific question
    /// (question_index, answer)
    pub on_set_answer: Callback<(usize, String)>,
    /// Callback to toggle a multi-select option for a specific question
    /// (question_index, option_index)
    pub on_toggle_option: Callback<(usize, usize)>,
    /// AskUserQuestion: whether Submit is enabled (all single-select questions
    /// answered). Multi-select questions never disable it — empties are guarded
    /// by [`Self::submit_warning`] instead.
    #[prop_or(true)]
    pub submit_enabled: bool,
    /// AskUserQuestion: when `Some`, the two-step confirm is active — render
    /// this amber warning near Submit and relabel the button "Submit anyway".
    #[prop_or_default]
    pub submit_warning: Option<String>,
    /// AskUserQuestion: fully-resolved submit-button label from the handler.
    #[prop_or_default]
    pub submit_button_label: String,
}

/// Permission dialog component - handles both regular permissions and AskUserQuestion
#[function_component(PermissionDialog)]
pub fn permission_dialog(props: &PermissionDialogProps) -> Html {
    let perm = &props.permission;

    if perm.requires_fresh_human_decision() {
        let preview = format_permission_input(&perm.tool_name, &perm.input);
        return html! {
            <CollapsiblePrompt icon="⚠️" title="Managed checkpoint" summary={perm.tool_name.clone()}
                dialog_ref={props.dialog_ref.clone()} onkeydown={Callback::noop()}>
                <div class="permission-body"><pre class="permission-input">{preview}</pre></div>
                if props.home_browser {
                    <div class="permission-options">
                        {for [(shared::HumanDecision::Allow, "Allow once"), (shared::HumanDecision::Deny, "Deny once"), (shared::HumanDecision::Cancel, "Cancel")].into_iter().map(|(decision,label)| {
                            // Bind the click to the exact card that was displayed.
                            // A replacement prompt can never inherit this answer.
                            let checkpoint = perm.request_id.clone();
                            let onclick = props.on_managed_decision.reform(move |_| shared::ClientToServer::ManagedPermissionResponse {request_id: checkpoint.clone(), decision});
                            html! { <button type="button" class="permission-option" {onclick}>{label}</button> }
                        })}
                    </div>
                } else {
                    <p>{"Open the home portal in a signed-in browser to answer this checkpoint."}</p>
                }
            </CollapsiblePrompt>
        };
    }

    // Check if this is an AskUserQuestion
    if perm.tool_name == "AskUserQuestion" {
        if let Some(parsed) = parse_ask_user_question(&perm.input) {
            return render_ask_user_question(props, &parsed);
        }
    }

    // Check if this is ExitPlanMode
    if perm.tool_name == "ExitPlanMode" {
        return render_exitplanmode_permission(props);
    }

    // Regular permission dialog
    render_standard_permission(props)
}

/// Build the keyboard navigation callback shared by permission dialogs
/// (arrow/vim keys to move the selection, Enter/Space to confirm)
fn nav_keydown(props: &PermissionDialogProps) -> Callback<KeyboardEvent> {
    let on_select_up = props.on_select_up.clone();
    let on_select_down = props.on_select_down.clone();
    let on_confirm = props.on_confirm.clone();

    Callback::from(move |e: KeyboardEvent| match e.key().as_str() {
        "ArrowUp" | "k" => {
            e.prevent_default();
            on_select_up.emit(());
        }
        "ArrowDown" | "j" => {
            e.prevent_default();
            on_select_down.emit(());
        }
        "Enter" | " " => {
            e.prevent_default();
            on_confirm.emit(());
        }
        _ => {}
    })
}

/// Render the selectable option rows shared by permission dialogs
fn render_options(props: &PermissionDialogProps, options: &[(&str, &str)]) -> Html {
    options
        .iter()
        .enumerate()
        .map(|(i, (class, label))| {
            let is_selected = i == props.selected;
            let cursor = if is_selected { ">" } else { " " };
            let item_class = if is_selected {
                format!("permission-option selected {}", class)
            } else {
                format!("permission-option {}", class)
            };
            let on_select_and_confirm = props.on_select_and_confirm.clone();
            let onclick = Callback::from(move |_| {
                on_select_and_confirm.emit(i);
            });
            html! {
                <div class={item_class} {onclick}>
                    <span class="option-cursor">{ cursor }</span>
                    <span class="option-label">{ *label }</span>
                </div>
            }
        })
        .collect::<Html>()
}

/// Keys the collapsed shell swallows-and-reopens on instead of forwarding.
///
/// While collapsed the option rows are not on screen, so letting these through
/// to [`nav_keydown`] would move a selection the user cannot see — or, on
/// Enter/Space, confirm an Allow/Deny blind. Any of them re-opens the prompt
/// instead, which is both safe and how you'd expect a collapsed control to
/// behave.
const REOPEN_KEYS: &[&str] = &["ArrowUp", "ArrowDown", "j", "k", "Enter", " "];

/// Props for [`CollapsiblePrompt`].
#[derive(Properties, PartialEq)]
struct CollapsiblePromptProps {
    /// Extra class on the container, selecting the per-kind palette
    /// (e.g. `ask-user-question`).
    #[prop_or_default]
    variant: Option<&'static str>,
    /// Leading glyph in the toggle bar.
    icon: &'static str,
    /// Toggle-bar label.
    title: &'static str,
    /// One-line gist rendered only while collapsed, so a folded prompt still
    /// says what it is waiting for.
    summary: String,
    /// Focus target for the handler's focus management — stays on the
    /// container so collapsing never moves it.
    dialog_ref: NodeRef,
    /// The prompt's own key handling. Forwarded only while expanded.
    onkeydown: Callback<KeyboardEvent>,
    #[prop_or_default]
    children: Html,
}

/// Collapsible shell shared by every permission prompt.
///
/// **Why this exists.** `.permission-prompt` is a flex *sibling* of the
/// transcript inside `.session-view`, which is a fixed-height flex column. Any
/// height the prompt takes comes straight out of `.session-view-scroll-area`
/// (`flex: 1; min-height: 0`), so a tall prompt — a many-option question, a
/// long plan — squeezes the transcript down to an unreadable sliver. It reads
/// as "the popup blocks me from scrolling back", even though nothing overlays
/// anything. Folding the prompt to its toggle bar hands that space back.
///
/// Prompts open **expanded**, so nothing is ever missed; collapsing is a
/// deliberate act. State is per-instance, and the handler keys each request by
/// `request_id`, so a new prompt always arrives open rather than inheriting the
/// last one's fold.
#[function_component(CollapsiblePrompt)]
fn collapsible_prompt(props: &CollapsiblePromptProps) -> Html {
    let collapsed = use_state(|| false);

    let onkeydown = {
        let collapsed = collapsed.clone();
        let inner = props.onkeydown.clone();
        Callback::from(move |e: KeyboardEvent| {
            if *collapsed {
                if REOPEN_KEYS.contains(&e.key().as_str()) {
                    e.prevent_default();
                    collapsed.set(false);
                }
                return;
            }
            inner.emit(e);
        })
    };

    let ontoggle = {
        let collapsed = collapsed.clone();
        Callback::from(move |_| collapsed.set(!*collapsed))
    };

    // Enter/Space on the focused toggle already fires its click. Without this
    // the same keypress also bubbles to the container and confirms the
    // prompt — collapsing would answer it.
    let toggle_onkeydown = Callback::from(|e: KeyboardEvent| {
        if matches!(e.key().as_str(), "Enter" | " ") {
            e.stop_propagation();
        }
    });

    let mut class = classes!("permission-prompt");
    if let Some(variant) = props.variant {
        class.push(variant);
    }
    if *collapsed {
        class.push("collapsed");
    }

    let toggle_title = if *collapsed {
        "Expand this prompt"
    } else {
        "Collapse this prompt to free up the transcript"
    };

    html! {
        <div {class} ref={props.dialog_ref.clone()} tabindex="0" {onkeydown}>
            <button
                type="button"
                class="permission-collapse-toggle"
                aria-expanded={(!*collapsed).to_string()}
                title={toggle_title}
                onclick={ontoggle}
                onkeydown={toggle_onkeydown}
            >
                <span class="collapse-caret">{ if *collapsed { "\u{25b8}" } else { "\u{25be}" } }</span>
                <span class="permission-icon">{ props.icon }</span>
                <span class="permission-title">{ props.title }</span>
                if *collapsed {
                    <span class="collapse-summary">{ &props.summary }</span>
                }
            </button>
            if !*collapsed {
                { props.children.clone() }
            }
        </div>
    }
}

/// Render the standard permission dialog (Allow/Deny)
fn render_standard_permission(props: &PermissionDialogProps) -> Html {
    let perm = &props.permission;
    let input_preview = format_permission_input(&perm.tool_name, &perm.input);
    let has_suggestions = perm.can_remember();

    let onkeydown = nav_keydown(props);

    // Build options list
    let options: Vec<(&str, &str)> = if has_suggestions {
        vec![
            ("allow", "Allow"),
            ("remember", "Allow & Remember"),
            ("deny", "Deny"),
        ]
    } else {
        vec![("allow", "Allow"), ("deny", "Deny")]
    };

    html! {
        <CollapsiblePrompt
            icon="⚠️"
            title="Permission Required"
            summary={perm.tool_name.clone()}
            dialog_ref={props.dialog_ref.clone()}
            {onkeydown}
        >
            <div class="permission-body">
                <div class="permission-tool">
                    <span class="tool-label">{ "Tool:" }</span>
                    <span class="tool-name">{ &perm.tool_name }</span>
                </div>
                <div class="permission-input">
                    <pre>{ input_preview }</pre>
                </div>
            </div>
            <div class="permission-options">
                { render_options(props, &options) }
            </div>
            <div class="permission-hint">
                { "↑↓ or tap to select" }
            </div>
        </CollapsiblePrompt>
    }
}

/// Render the AskUserQuestion specialized UI - supports multiple questions
/// Free-text "Other" answer row for [`render_ask_user_question`].
///
/// Self-contained on purpose. It must live in its OWN container, not inside
/// `.question-options`: those option rows re-render their `class` (selected ↔
/// unselected) on every keystroke, and a text `<input>` sharing that churning
/// list gets remounted by Yew's reconciliation — the node is torn down and
/// rebuilt per keystroke, so focus drops and you can only enter one character
/// at a time.
///
/// It owns its draft in local `use_state` and only *emits* upward — it never
/// reads the answer back from props. So neither sibling churn nor a parent
/// answer change touches the input node (focus + caret stay put), and clicking
/// a preset option no longer wipes the typed text.
#[derive(Properties, PartialEq)]
struct CustomAnswerInputProps {
    /// Whether the typed answer is the active selection (drives the icon only).
    selected: bool,
    /// Emits the typed text upward (the parent binds the question index).
    on_input: Callback<String>,
}

#[function_component(CustomAnswerInput)]
fn custom_answer_input(props: &CustomAnswerInputProps) -> Html {
    let draft = use_state(String::new);

    let oninput = {
        let draft = draft.clone();
        let on_input = props.on_input.clone();
        Callback::from(move |e: InputEvent| {
            let value = e.target_unchecked_into::<HtmlInputElement>().value();
            draft.set(value.clone());
            on_input.emit(value);
        })
    };

    let row_class = if props.selected {
        "question-option custom selected"
    } else {
        "question-option custom"
    };
    let icon = if props.selected { "●" } else { "○" };

    html! {
        <div class={row_class}>
            <span class="option-icon">{ icon }</span>
            <div class="option-content">
                <input
                    type="text"
                    class="question-custom-input"
                    placeholder="Something else…"
                    value={(*draft).clone()}
                    {oninput}
                />
            </div>
        </div>
    }
}

fn render_ask_user_question(props: &PermissionDialogProps, parsed: &AskUserQuestionInput) -> Html {
    // Enter submits — but only when Submit is enabled (all single-select
    // questions answered). The handler runs the empty-multi-select confirm gate
    // on the emitted signal, exactly like the button, so Enter and click share
    // the two-step behavior.
    let submit_enabled = props.submit_enabled;
    let on_submit_key = props.on_submit.clone();
    let onkeydown = Callback::from(move |e: KeyboardEvent| {
        if e.key() == "Enter" && submit_enabled {
            e.prevent_default();
            on_submit_key.emit(());
        }
    });

    let on_submit_click = props.on_submit.clone();
    let submit_onclick = Callback::from(move |_| on_submit_click.emit(()));

    // Collapsed gist: answer progress plus what is being asked. A question
    // counts as answered by a picked/typed answer OR a ticked multi-select box,
    // since those two live in separate maps.
    let total = parsed.questions.len();
    let answered = (0..total)
        .filter(|i| {
            props.question_answers.contains_key(i)
                || props
                    .multi_select_options
                    .get(i)
                    .is_some_and(|opts| !opts.is_empty())
        })
        .count();
    let gist = match parsed.questions.as_slice() {
        [only] if !only.header.is_empty() => only.header.clone(),
        [only] => only.question.clone(),
        _ => format!("{} questions", total),
    };
    // Overflow is clipped by CSS rather than truncated here, so the bar adapts
    // to the pane width instead of guessing at a character count.
    let summary = format!("{}/{} answered · {}", answered, total, gist);
    let title = if total == 1 { "Question" } else { "Questions" };

    html! {
        <CollapsiblePrompt
            variant="ask-user-question"
            icon="❓"
            {title}
            {summary}
            dialog_ref={props.dialog_ref.clone()}
            {onkeydown}
        >
            {
                parsed.questions.iter().enumerate().map(|(q_idx, q)| {
                    let is_multi = q.multi_select;
                    let current_answer = props.question_answers.get(&q_idx);
                    let is_answered = current_answer.is_some();
                    let multi_selected = props.multi_select_options.get(&q_idx).cloned().unwrap_or_default();

                    let question_class = if is_answered {
                        "question-container answered"
                    } else {
                        "question-container"
                    };

                    html! {
                        <div class={question_class}>
                            <div class="question-header-badge">
                                {
                                    if !q.header.is_empty() {
                                        html! { <span class="badge">{ &q.header }</span> }
                                    } else {
                                        html! {}
                                    }
                                }
                                {
                                    if is_multi {
                                        html! { <span class="multi-badge">{ "multi-select" }</span> }
                                    } else {
                                        html! {}
                                    }
                                }
                                {
                                    if let Some(answer) = current_answer {
                                        html! { <span class="answer-badge">{ format!("✓ {}", answer) }</span> }
                                    } else {
                                        html! {}
                                    }
                                }
                            </div>
                            <div class="question-text">{ &q.question }</div>
                            <div class="question-options">
                                {
                                    q.options.iter().enumerate().map(|(opt_idx, opt)| {
                                        let is_selected = if is_multi {
                                            multi_selected.contains(&opt_idx)
                                        } else {
                                            // For single-select, check if this is the current answer
                                            current_answer.map(|a| a == &opt.label).unwrap_or(false)
                                        };
                                        let item_class = if is_selected {
                                            "question-option selected"
                                        } else {
                                            "question-option"
                                        };
                                        let label_clone = opt.label.clone();
                                        let on_set_answer = props.on_set_answer.clone();
                                        let on_toggle = props.on_toggle_option.clone();
                                        let onclick = if is_multi {
                                            Callback::from(move |_| on_toggle.emit((q_idx, opt_idx)))
                                        } else {
                                            Callback::from(move |_| on_set_answer.emit((q_idx, label_clone.clone())))
                                        };
                                        let icon = if is_selected {
                                            if is_multi { "☑" } else { "●" }
                                        } else if is_multi {
                                            "☐"
                                        } else {
                                            "○"
                                        };

                                        html! {
                                            // Key each option row so Yew matches them by key across
                                            // re-renders instead of churning the list when the
                                            // selected class flips on every keystroke.
                                            <div class={item_class} key={opt_idx.to_string()} onclick={onclick}>
                                                <span class="option-icon">{ icon }</span>
                                                <div class="option-content">
                                                    <span class="option-label">{ &opt.label }</span>
                                                    {
                                                        if !opt.description.is_empty() {
                                                            html! { <span class="option-description">{ &opt.description }</span> }
                                                        } else {
                                                            html! {}
                                                        }
                                                    }
                                                </div>
                                            </div>
                                        }
                                    }).collect::<Html>()
                                }
                            </div>
                            { {
                                // Free-text "Other" escape hatch in its OWN container, deliberately
                                // OUTSIDE `.question-options`. The option rows above re-render their
                                // class every keystroke; an <input> sharing that list got remounted
                                // (focus loss, one char at a time). Isolated here the input node is
                                // positionally stable and keeps focus. See CustomAnswerInput's doc.
                                // `selected` only highlights the row when the active answer matches
                                // no preset (single) or the multi-select join.
                                let joined_multi: String = multi_selected
                                    .iter()
                                    .filter_map(|&i| q.options.get(i).map(|o| o.label.clone()))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                let matches_option =
                                    q.options.iter().any(|o| current_answer == Some(&o.label));
                                let matches_multi = !joined_multi.is_empty()
                                    && current_answer.map(|a| a == &joined_multi).unwrap_or(false);
                                let custom_active = matches!(
                                    current_answer,
                                    Some(a) if !a.is_empty() && !matches_option && !matches_multi
                                );
                                let on_set_answer = props.on_set_answer.clone();
                                let on_input = Callback::from(move |value: String| {
                                    on_set_answer.emit((q_idx, value));
                                });
                                html! {
                                    <div class="question-custom-row">
                                        <CustomAnswerInput selected={custom_active} {on_input} />
                                    </div>
                                }
                            } }
                        </div>
                    }
                }).collect::<Html>()
            }
            <div class="question-submit-section">
                {
                    // Two-step confirm: amber warning naming the empty
                    // multi-select question(s). A second Submit proceeds.
                    if let Some(warning) = &props.submit_warning {
                        html! {
                            <div class="question-submit-warning">
                                { warning }
                            </div>
                        }
                    } else {
                        html! {}
                    }
                }
                <div class="question-submit-actions">
                    <button
                        class="submit-all-answers"
                        onclick={submit_onclick}
                        disabled={!props.submit_enabled}
                    >
                        { &props.submit_button_label }
                    </button>
                    <button
                        type="button"
                        class="skip-questions"
                        title="Dismiss without answering; the agent is told you skipped"
                        onclick={props.on_skip.reform(|_: MouseEvent| ())}
                    >
                        { "Skip" }
                    </button>
                </div>
                <div class="question-hint">
                    { "Click options to answer each question, then submit, or skip to continue without answering" }
                </div>
            </div>
        </CollapsiblePrompt>
    }
}

/// Render the ExitPlanMode permission dialog
fn render_exitplanmode_permission(props: &PermissionDialogProps) -> Html {
    let perm = &props.permission;

    let onkeydown = nav_keydown(props);

    // Decode the per-tool input typed instead of JSON-poking field names.
    // `perm.input` stays a `serde_json::Value` envelope (it carries different shapes per tool);
    // we parse to the typed `ToolInput` enum at this dispatch site and pull the
    // `ExitPlanMode` variant's `allowed_prompts` directly.
    let allowed_prompts: Vec<AllowedPrompt> =
        serde_json::from_value::<ToolInput>(perm.input.clone())
            .ok()
            .and_then(|t| match t {
                ToolInput::ExitPlanMode(epm) => epm.allowed_prompts,
                _ => None,
            })
            .unwrap_or_default();

    let options: Vec<(&str, &str)> = vec![("allow", "Allow"), ("deny", "Deny")];

    let plan_summary = match allowed_prompts.len() {
        0 => "no extra permissions requested".to_string(),
        1 => "1 permission requested".to_string(),
        n => format!("{} permissions requested", n),
    };

    html! {
        <CollapsiblePrompt
            variant="exitplanmode-permission"
            icon="📋"
            title="Plan Ready"
            summary={plan_summary}
            dialog_ref={props.dialog_ref.clone()}
            {onkeydown}
        >
            <div class="permission-body">
                {
                    if !allowed_prompts.is_empty() {
                        html! {
                            <div class="exitplan-permissions">
                                <div class="exitplan-permissions-header">{ "Requested permissions:" }</div>
                                {
                                    allowed_prompts.iter().map(|p| html! {
                                        <div class="exitplan-permission-item">
                                            <span class="permission-tool-name">{ &p.tool }</span>
                                            <span class="permission-separator">{ ": " }</span>
                                            <span class="permission-description">{ &p.prompt }</span>
                                        </div>
                                    }).collect::<Html>()
                                }
                            </div>
                        }
                    } else {
                        html! {
                            <div class="exitplan-no-permissions">
                                { "No additional permissions requested." }
                            </div>
                        }
                    }
                }
            </div>
            <div class="permission-options">
                { render_options(props, &options) }
            </div>
            <div class="permission-hint">
                { "↑↓ or tap to select" }
            </div>
        </CollapsiblePrompt>
    }
}
