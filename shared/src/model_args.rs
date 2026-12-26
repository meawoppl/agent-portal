//! The model argument in an agent's launch arguments, shared by the launch
//! dialog (which builds it) and the backend (which rewrites it when a running
//! session's model is changed). Keeping one encoding stops the two drifting:
//! a rewrite that missed the dialog's form would leave two model arguments.

use crate::AgentType;

/// The launch arguments that select `model` for `agent_type`. Empty for an
/// empty model, meaning the agent's own default.
pub fn model_cli_args(agent_type: AgentType, model: &str) -> Vec<String> {
    if model.is_empty() {
        return Vec::new();
    }
    match agent_type {
        AgentType::Codex => vec!["-c".to_string(), format!("model={model}")],
        AgentType::Claude | AgentType::Muse | AgentType::Antigravity => {
            vec!["--model".to_string(), model.to_string()]
        }
    }
}

/// `args` with any model argument removed and `model` selected instead.
///
/// Removes every form an agent accepts, not only the one the dialog writes,
/// so a hand-written `--model=x` or `--config model=x` cannot survive beside
/// the new choice and win on the agent's own precedence.
pub fn with_model(agent_type: AgentType, args: &[String], model: &str) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len() + 2);
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = args.get(i + 1).map(String::as_str);
        let (is_model, width) = match agent_type {
            AgentType::Codex => match arg {
                "-c" | "--config" if next.is_some_and(is_codex_model_setting) => (true, 2),
                _ if arg
                    .strip_prefix("--config=")
                    .is_some_and(is_codex_model_setting) =>
                {
                    (true, 1)
                }
                _ => (false, 1),
            },
            AgentType::Claude | AgentType::Muse | AgentType::Antigravity => match arg {
                "--model" if next.is_some() => (true, 2),
                _ if arg.starts_with("--model=") => (true, 1),
                _ => (false, 1),
            },
        };
        if !is_model {
            kept.push(args[i].clone());
        }
        i += width;
    }
    kept.extend(model_cli_args(agent_type, model));
    kept
}

fn is_codex_model_setting(setting: &str) -> bool {
    setting
        .split_once('=')
        .is_some_and(|(key, _)| key.trim() == "model")
}

/// Check a model identifier before it is stored as a launch argument: it must
/// read as one value, not as a flag or several arguments.
pub fn validate_model_id(model: &str) -> Result<&str, &'static str> {
    let model = model.trim();
    if model.is_empty() {
        return Err("Choose a model");
    }
    if model.len() > 128 {
        return Err("Model name is too long");
    }
    if model.starts_with('-') || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Model name must be a single identifier");
    }
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn claude_model_is_replaced_in_every_form() {
        let before = args(&[
            "--verbose",
            "--model",
            "claude-opus-5-5",
            "--model=opus",
            "-p",
        ]);
        assert_eq!(
            with_model(AgentType::Claude, &before, "claude-opus-5-6"),
            args(&["--verbose", "-p", "--model", "claude-opus-5-6"])
        );
    }

    #[test]
    fn codex_model_setting_is_replaced_and_other_settings_kept() {
        let before = args(&[
            "-c",
            "model=gpt-6-astra",
            "-c",
            "model_reasoning_effort=high",
            "--config=model = gpt-6.2-astra",
        ]);
        assert_eq!(
            with_model(AgentType::Codex, &before, "gpt-6.3-astra"),
            args(&[
                "-c",
                "model_reasoning_effort=high",
                "-c",
                "model=gpt-6.3-astra"
            ])
        );
    }

    #[test]
    fn a_model_is_added_when_none_was_set() {
        assert_eq!(
            with_model(AgentType::Claude, &[], "claude-opus-5-6"),
            args(&["--model", "claude-opus-5-6"])
        );
    }

    #[test]
    fn model_ids_must_be_one_value() {
        assert_eq!(
            validate_model_id(" claude-opus-5-6 "),
            Ok("claude-opus-5-6")
        );
        assert!(validate_model_id("").is_err());
        assert!(validate_model_id("--dangerously-skip-permissions").is_err());
        assert!(validate_model_id("opus --verbose").is_err());
    }
}
