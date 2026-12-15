use crate::components::markdown::linkify_urls;
use crate::components::tool_renderers::extract_tool_input;
use serde_json::Value;
use shared::fmt::format_duration;
use shared::BashInput;
use yew::prelude::*;

#[derive(Properties, PartialEq)]
struct BashToolProps {
    command: AttrValue,
    #[prop_or_default]
    description: Option<AttrValue>,
    #[prop_or_default]
    timeout_str: Option<AttrValue>,
    background: bool,
}

#[function_component(BashTool)]
fn bash_tool(props: &BashToolProps) -> Html {
    let expanded = use_state(|| false);
    let command = &*props.command;

    let toggle = {
        let expanded = expanded.clone();
        Callback::from(move |_: MouseEvent| {
            expanded.set(!*expanded);
        })
    };

    let cmd_class = if *expanded {
        "bash-command-inline expanded"
    } else {
        "bash-command-inline"
    };

    html! {
        <div class="tool-use bash-tool">
            <div class="tool-use-header">
                <span class="tool-icon">{ "$" }</span>
                <span class="tool-name">{ "Bash" }</span>
                <code class={cmd_class} onclick={toggle} title="Click to expand">
                    { linkify_urls(command) }
                </code>
                <span class="tool-header-spacer"></span>
                {
                    if props.background {
                        html! { <span class="tool-badge background">{ "background" }</span> }
                    } else {
                        html! {}
                    }
                }
                {
                    if let Some(t) = &props.timeout_str {
                        html! { <span class="tool-meta timeout">{ format!("timeout={}", t) }</span> }
                    } else {
                        html! {}
                    }
                }
            </div>
            {
                if let Some(desc) = &props.description {
                    html! { <div class="bash-description">{ desc }</div> }
                } else {
                    html! {}
                }
            }
        </div>
    }
}

pub(crate) fn render_live_bash(input: Option<Value>, partial_json: &str) -> Html {
    if let Some(input) = input.filter(|v| v["command"].as_str().is_some_and(|s| !s.is_empty())) {
        return render_bash_tool(&input);
    }
    use shared::bash_command_preview::{command_offset, decode_fragment};
    if let Some((command, _, _)) = command_offset(partial_json)
        .and_then(|start| decode_fragment(&partial_json[start..]))
        .filter(|(s, _, _)| !s.is_empty())
    {
        return html! {<BashTool command={command.to_string()} background={false} />};
    }
    html! {<div class="tool-use live-tool-use">
        <span class="tool-name">{"Bash"}</span><span class="muted">{" Receiving command…"}</span>
    </div>}
}

pub fn render_bash_tool(input: &Value) -> Html {
    let bash = extract_tool_input::<BashInput>(input).unwrap_or(BashInput {
        command: String::new(),
        description: None,
        timeout: None,
        run_in_background: None,
        allowed_domains: None,
    });

    let timeout_str = bash.timeout.map(format_duration);
    let background = bash.run_in_background.unwrap_or(false);

    html! {
        <BashTool
            command={bash.command}
            description={bash.description.map(AttrValue::from)}
            timeout_str={timeout_str.map(AttrValue::from)}
            {background}
        />
    }
}
