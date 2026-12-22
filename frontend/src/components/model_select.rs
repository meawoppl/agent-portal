//! Shared model picker fed by the SDK model catalogs, used by both the launch
//! and schedule dialogs.
//!
//! The catalog options, the `agent_type` -> CLI-argument mapping, and the
//! `extract_model_arg` routine that recognizes those args when editing an
//! existing task all live together so they can't drift apart: `extract_model_arg`
//! must keep recognizing exactly what `model_cli_args` emits, and it only treats
//! a value as a model when the picker actually offers it as an option.

use antigravity_codes::AntigravityModel;
use claude_codes::ClaudeModel;
use codex_codes::CodexModel;
use muse_codes::MuseModel;
use shared::AgentType;
use web_sys::HtmlSelectElement;
use yew::prelude::*;

/// Build the CLI args that select `model_value` for the given agent. An empty
/// value means "agent default" and emits no args. Mirrors the mapping used when
/// launching a session so the two paths stay identical.
pub fn model_cli_args(agent_type: AgentType, model_value: &str) -> Vec<String> {
    if model_value.is_empty() {
        return Vec::new();
    }
    match agent_type {
        AgentType::Claude => vec!["--model".to_string(), model_value.to_string()],
        AgentType::Codex => vec!["-c".to_string(), format!("model={model_value}")],
        AgentType::Muse | AgentType::Antigravity => {
            vec!["--model".to_string(), model_value.to_string()]
        }
    }
}

/// `(cli_arg, display_name, is_alias)` tuples that populate the picker for
/// `agent_type`. CodexModel::known includes hidden models without visibility
/// metadata. Mirror the CLI picker while preserving explicit args on edit.
fn model_catalog(agent_type: AgentType) -> Vec<(&'static str, &'static str, bool)> {
    match agent_type {
        AgentType::Claude => ClaudeModel::known()
            .iter()
            .map(|m| (m.cli_arg(), m.display_name(), m.is_alias()))
            .collect(),
        AgentType::Muse => MuseModel::known()
            .iter()
            .map(|m| (m.cli_arg(), m.display_name(), false))
            .collect(),
        AgentType::Antigravity => AntigravityModel::known()
            .iter()
            .map(|m| (m.cli_arg(), m.display_name(), m.is_alias()))
            .collect(),
        AgentType::Codex => CodexModel::known()
            .iter()
            .filter(|m| {
                !matches!(
                    m,
                    CodexModel::CodexAutoReview
                        | CodexModel::GptReserve
                        | CodexModel::Gpt56Sol
                        | CodexModel::Gpt56Terra
                )
            })
            .map(|m| (m.cli_arg(), m.display_name(), false))
            .collect(),
    }
}

/// Whether `value` is a model the picker for `agent_type` offers as an option.
pub fn is_known_model(agent_type: AgentType, value: &str) -> bool {
    !value.is_empty()
        && model_catalog(agent_type)
            .iter()
            .any(|(cli, _, _)| *cli == value)
}

/// Pull a picker-selectable model argument out of `args`, returning the model
/// value (its CLI arg) and the remaining args with that model argument removed.
///
/// Recognizes only the forms the picker emits, and only when the value is a
/// model the picker offers:
///   * Claude: `--model <value>`
///   * Codex: `-c model=<value>`
///   * Muse: `--model <value>`
///
/// A malformed form (`--model` with no following value), an unknown model value
/// (`--model some-future-model`), or the absence of any model argument all yield
/// `(None, args unchanged)` so the arg is left in the extra-args field untouched
/// instead of being silently dropped.
pub fn extract_model_arg(args: &[String], agent_type: AgentType) -> (Option<String>, Vec<String>) {
    let mut i = 0;
    while i < args.len() {
        let matched: Option<String> = match agent_type {
            AgentType::Claude | AgentType::Muse | AgentType::Antigravity => {
                if args[i] == "--model"
                    && i + 1 < args.len()
                    && is_known_model(agent_type, &args[i + 1])
                {
                    Some(args[i + 1].clone())
                } else {
                    None
                }
            }
            AgentType::Codex => {
                if args[i] == "-c" && i + 1 < args.len() {
                    args[i + 1]
                        .strip_prefix("model=")
                        .filter(|v| is_known_model(agent_type, v))
                        .map(|v| v.to_string())
                } else {
                    None
                }
            }
        };

        if let Some(value) = matched {
            let mut rest = Vec::with_capacity(args.len() - 2);
            rest.extend_from_slice(&args[..i]);
            rest.extend_from_slice(&args[i + 2..]);
            return (Some(value), rest);
        }
        i += 1;
    }
    (None, args.to_vec())
}

#[derive(Properties, PartialEq)]
pub struct ModelSelectProps {
    pub agent_type: AgentType,
    /// Currently selected model CLI arg, or `""` for the agent's own default.
    pub value: String,
    /// Fires with the newly selected model CLI arg (`""` = agent default).
    pub on_change: Callback<String>,
    /// CSS class for the underlying `<select>`. Defaults to the launcher-select
    /// styling used by the launch dialog; the schedule dialog passes `""` so it
    /// inherits `.sched-field select`.
    #[prop_or_else(|| "launcher-select".to_string())]
    pub class: String,
    #[prop_or_default]
    pub id: Option<AttrValue>,
    #[prop_or_default]
    pub disabled: bool,
    /// Require a concrete model when the caller cannot use the agent default.
    #[prop_or_default]
    pub required: bool,
}

/// A `<select>` whose options are the SDK model catalog for `agent_type`.
/// `""` (the leading "Agent default" option) means the agent's own default.
///
/// A `<select>` is inherently focus-stable (no controlled-text-input caret
/// churn), so no keyed sub-component is needed here.
#[function_component(ModelSelect)]
pub fn model_select(props: &ModelSelectProps) -> Html {
    let onchange = {
        let on_change = props.on_change.clone();
        Callback::from(move |e: Event| {
            if let Some(select) = e.target_dyn_into::<HtmlSelectElement>() {
                on_change.emit(select.value());
            }
        })
    };

    let selected = props.value.clone();
    let option = move |cli: &str, label: &str| -> Html {
        html! {
            <option value={cli.to_string()} selected={selected == cli}>{ label }</option>
        }
    };

    let catalog = model_catalog(props.agent_type);
    let options: Html = match props.agent_type {
        AgentType::Claude => html! {
            <>
                <optgroup label="Aliases — track the newest model">
                    { for catalog.iter().filter(|(_, _, alias)| *alias)
                        .map(|(cli, label, _)| option(cli, label)) }
                </optgroup>
                <optgroup label="Pinned models">
                    { for catalog.iter().filter(|(_, _, alias)| !*alias)
                        .map(|(cli, label, _)| option(cli, label)) }
                </optgroup>
            </>
        },
        AgentType::Codex | AgentType::Muse | AgentType::Antigravity => html! {
            { for catalog.iter().map(|(cli, label, _)| option(cli, label)) }
        },
    };

    html! {
        <select id={props.id.clone()} class={props.class.clone()} disabled={props.disabled} required={props.required} {onchange}>
            if !props.required {
            <option value="" selected={props.value.is_empty()}>{ "Agent default" }</option>
            }
            if !props.value.is_empty() && !catalog.iter().any(|(cli, _, _)| *cli == props.value) {
                { option(&props.value, &format!("{} (saved model)", props.value)) }
            }
            { options }
        </select>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// A model that appears in the Claude catalog (used so the tests don't hard
    /// code a specific value that may churn as the SDK updates).
    fn a_known_claude_model() -> String {
        ClaudeModel::known()[0].cli_arg().to_string()
    }

    /// A model that appears in the Codex catalog and is offered by the picker.
    fn a_known_codex_model() -> String {
        model_catalog(AgentType::Codex)[0].0.to_string()
    }

    #[test]
    fn hidden_codex_models_stay_in_extra_args_when_editing_schedules() {
        for model in [
            "codex-auto-review",
            "gpt-reserve",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
        ] {
            assert!(!is_known_model(AgentType::Codex, model));
            let input = args(&["-c", &format!("model={model}"), "--verbose"]);
            assert_eq!(extract_model_arg(&input, AgentType::Codex), (None, input));
        }
    }

    fn a_known_muse_model() -> String {
        MuseModel::known()[0].cli_arg().to_string()
    }

    fn a_known_antigravity_model() -> String {
        AntigravityModel::known()[0].cli_arg().to_string()
    }

    #[test]
    fn antigravity_picker_omits_retired_gemini_models() {
        // Google closed these to new users (404) and shuts them down 2026-12-01.
        for retired in ["gemini-2.5-pro", "gemini-2.5-flash"] {
            assert!(!is_known_model(AgentType::Antigravity, retired));
        }
        assert!(is_known_model(AgentType::Antigravity, "gemini-3.8-flash"));
    }

    #[test]
    fn muse_catalog_models_are_selectable_and_round_trip_schedule_args() {
        // The SDK catalog drives the picker; new models must survive schedule editing.
        for model in ["muse-wonder-1.0", "muse-ember-1.0", "muse-ember-1.1"] {
            assert!(model_catalog(AgentType::Muse)
                .iter()
                .any(|entry| entry.0 == model));
            let input = model_cli_args(AgentType::Muse, model);
            let (found, rest) = extract_model_arg(&input, AgentType::Muse);
            assert_eq!(found.as_deref(), Some(model));
            assert!(rest.is_empty());
        }
    }

    #[test]
    fn extract_claude_model_and_strips_it() {
        let model = a_known_claude_model();
        let (found, rest) =
            extract_model_arg(&args(&["--model", &model, "--verbose"]), AgentType::Claude);
        assert_eq!(found.as_deref(), Some(model.as_str()));
        assert_eq!(rest, args(&["--verbose"]));
    }

    #[test]
    fn codex_models_are_selectable_and_round_trip_schedule_args() {
        for (model, label) in [
            ("gpt-6.1-sol", "GPT-6.1-Sol"),
            ("gpt-6.3-astra", "GPT-6.3-Astra"),
        ] {
            assert!(model_catalog(AgentType::Codex).contains(&(model, label, false)));
            let mut input = model_cli_args(AgentType::Codex, model);
            assert_eq!(input, args(&["-c", &format!("model={model}")]));
            input.extend(args(&["-c", "model_reasoning_effort=high"]));
            let (found, rest) = extract_model_arg(&input, AgentType::Codex);
            assert_eq!(found.as_deref(), Some(model));
            assert_eq!(rest, args(&["-c", "model_reasoning_effort=high"]));
        }
    }

    #[test]
    fn extract_codex_model_and_strips_it() {
        let model = a_known_codex_model();
        let (found, rest) = extract_model_arg(
            &args(&["-c", &format!("model={model}"), "-c", "foo=bar"]),
            AgentType::Codex,
        );
        assert_eq!(found.as_deref(), Some(model.as_str()));
        assert_eq!(rest, args(&["-c", "foo=bar"]));
    }

    #[test]
    fn extract_muse_model_and_strips_it() {
        let model = a_known_muse_model();
        let (found, rest) =
            extract_model_arg(&args(&["--model", &model, "--verbose"]), AgentType::Muse);
        assert_eq!(found.as_deref(), Some(model.as_str()));
        assert_eq!(rest, args(&["--verbose"]));
    }

    #[test]
    fn extract_antigravity_model_and_strips_it() {
        let model = a_known_antigravity_model();
        let (found, rest) = extract_model_arg(
            &args(&["--model", &model, "--verbose"]),
            AgentType::Antigravity,
        );
        assert_eq!(found.as_deref(), Some(model.as_str()));
        assert_eq!(rest, args(&["--verbose"]));
    }

    #[test]
    fn extract_absent_leaves_args_untouched() {
        let input = args(&["--verbose", "-c", "foo=bar"]);
        let (found, rest) = extract_model_arg(&input, AgentType::Claude);
        assert_eq!(found, None);
        assert_eq!(rest, input);
    }

    #[test]
    fn extract_unrecognized_claude_value_is_left_in_args() {
        // A value the picker doesn't offer must NOT be stripped — it stays in
        // the extra-args field untouched instead of being silently dropped.
        let input = args(&["--model", "some-future-model", "--verbose"]);
        let (found, rest) = extract_model_arg(&input, AgentType::Claude);
        assert_eq!(found, None);
        assert_eq!(rest, input);
    }

    #[test]
    fn extract_unrecognized_codex_value_is_left_in_args() {
        let input = args(&["-c", "model=some-future-model"]);
        let (found, rest) = extract_model_arg(&input, AgentType::Codex);
        assert_eq!(found, None);
        assert_eq!(rest, input);
    }

    #[test]
    fn extract_unrecognized_muse_value_is_left_in_args() {
        let input = args(&["--model", "some-future-model"]);
        let (found, rest) = extract_model_arg(&input, AgentType::Muse);
        assert_eq!(found, None);
        assert_eq!(rest, input);
    }

    #[test]
    fn extract_dangling_model_flag_is_left_in_args() {
        // `--model` in trailing position with no value (unrecognized position).
        let input = args(&["--verbose", "--model"]);
        let (found, rest) = extract_model_arg(&input, AgentType::Claude);
        assert_eq!(found, None);
        assert_eq!(rest, input);
    }

    #[test]
    fn round_trips_what_model_cli_args_emits() {
        // Cover new concrete model IDs as well as aliases when the SDK catalog grows.
        for model in ClaudeModel::known() {
            let value = model.cli_arg();
            let args = model_cli_args(AgentType::Claude, value);
            let (found, rest) = extract_model_arg(&args, AgentType::Claude);
            assert_eq!(found.as_deref(), Some(value));
            assert!(rest.is_empty());
        }

        let muse = a_known_muse_model();
        let (found, rest) =
            extract_model_arg(&model_cli_args(AgentType::Muse, &muse), AgentType::Muse);
        assert_eq!(found.as_deref(), Some(muse.as_str()));
        assert!(rest.is_empty());

        let antigravity = a_known_antigravity_model();
        let (found, rest) = extract_model_arg(
            &model_cli_args(AgentType::Antigravity, &antigravity),
            AgentType::Antigravity,
        );
        assert_eq!(found.as_deref(), Some(antigravity.as_str()));
        assert!(rest.is_empty());

        let codex = a_known_codex_model();
        let (found, rest) =
            extract_model_arg(&model_cli_args(AgentType::Codex, &codex), AgentType::Codex);
        assert_eq!(found.as_deref(), Some(codex.as_str()));
        assert!(rest.is_empty());
    }

    #[test]
    fn model_cli_args_empty_is_agent_default() {
        assert!(model_cli_args(AgentType::Claude, "").is_empty());
        assert!(model_cli_args(AgentType::Codex, "").is_empty());
        assert!(model_cli_args(AgentType::Muse, "").is_empty());
        assert!(model_cli_args(AgentType::Antigravity, "").is_empty());
    }
}
