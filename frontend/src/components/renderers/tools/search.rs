use crate::components::renderers::tools::inputs::{
    GlobInput, GrepInput, WebFetchInput, WebSearchInput,
};
use serde_json::Value;
use yew::prelude::*;

use crate::components::expandable::ExpandableText;
use crate::components::renderers::tools::extract_tool_input;

pub fn render_glob_tool(input: &Value) -> Html {
    let typed = extract_tool_input::<GlobInput>(input);

    let pattern = typed.as_ref().map(|g| g.pattern.as_str()).unwrap_or("?");
    let path = typed.as_ref().and_then(|g| g.path.as_deref());

    html! {
        <div class="tool-use glob-tool">
            <div class="tool-use-header">
                <span class="tool-icon">{ "🔍" }</span>
                <span class="tool-name">{ "Glob" }</span>
                <code class="glob-pattern-inline">{ pattern }</code>
                {
                    if let Some(p) = path {
                        html! { <span class="tool-meta">{ format!("in {}", p) }</span> }
                    } else {
                        html! {}
                    }
                }
            </div>
        </div>
    }
}

pub fn render_grep_tool(input: &Value) -> Html {
    let typed = extract_tool_input::<GrepInput>(input);

    let pattern = typed.as_ref().map(|g| g.pattern.as_str()).unwrap_or("?");
    let path = typed.as_ref().and_then(|g| g.path.as_deref());
    let glob = typed.as_ref().and_then(|g| g.glob.as_deref());
    let file_type = typed.as_ref().and_then(|g| g.file_type.as_deref());
    let case_insensitive = typed
        .as_ref()
        .and_then(|g| g.case_insensitive)
        .unwrap_or(false);

    let has_options = glob.is_some() || file_type.is_some();

    html! {
        <div class="tool-use grep-tool">
            <div class="tool-use-header">
                <span class="tool-icon">{ "🔎" }</span>
                <span class="tool-name">{ "Grep" }</span>
                <code class="grep-pattern-inline">{ format!("/{}/", pattern) }</code>
                {
                    if case_insensitive {
                        html! { <span class="tool-badge">{ "-i" }</span> }
                    } else {
                        html! {}
                    }
                }
                {
                    if let Some(p) = path {
                        html! { <span class="tool-meta">{ format!("in {}", p) }</span> }
                    } else {
                        html! {}
                    }
                }
            </div>
            {
                if has_options {
                    html! {
                        <div class="grep-options">
                            {
                                if let Some(g) = glob {
                                    html! { <span class="grep-option">{ format!("--glob={}", g) }</span> }
                                } else {
                                    html! {}
                                }
                            }
                            {
                                if let Some(t) = file_type {
                                    html! { <span class="grep-option">{ format!("--type={}", t) }</span> }
                                } else {
                                    html! {}
                                }
                            }
                        </div>
                    }
                } else {
                    html! {}
                }
            }
        </div>
    }
}

pub fn render_webfetch_tool(input: &Value) -> Html {
    let typed = extract_tool_input::<WebFetchInput>(input);
    let url = typed.as_ref().map(|wf| wf.url.as_str()).unwrap_or("?");
    let prompt = typed.as_ref().map(|wf| wf.prompt.as_str());

    html! {
        <div class="tool-use webfetch-tool">
            <div class="tool-use-header">
                <span class="tool-icon">{ "🌐" }</span>
                <span class="tool-name">{ "WebFetch" }</span>
            </div>
            <div class="webfetch-url">
                <a href={url.to_string()} target="_blank" rel="noopener noreferrer">{ url }</a>
            </div>
            {
                if let Some(p) = prompt {
                    html! { <ExpandableText full_text={p.to_string()} max_len={crate::components::expandable::limits::WEBFETCH_PROMPT} class="webfetch-prompt" tag="div" /> }
                } else {
                    html! {}
                }
            }
        </div>
    }
}

pub fn render_websearch_tool(input: Option<&WebSearchInput>) -> Html {
    let query = input.map(|ws| ws.query.as_str()).unwrap_or("?");
    html! {
        <div class="tool-use websearch-tool">
            <div class="tool-use-header">
                <span class="tool-icon">{ "🔍" }</span>
                <span class="tool-name">{ "WebSearch" }</span>
            </div>
            <div class="websearch-query">{ format!("\"{}\"", query) }</div>
        </div>
    }
}

pub fn render_toolsearch_tool(query: &str, max_results: Option<u32>) -> Html {
    html! {
        <div class="tool-use websearch-tool">
            <div class="tool-use-header">
                <span class="tool-icon">{ "🧰" }</span>
                <span class="tool-name">{ "ToolSearch" }</span>
                {
                    if let Some(max_results) = max_results {
                        html! { <span class="tool-meta">{ format!("max {}", max_results) }</span> }
                    } else {
                        html! {}
                    }
                }
            </div>
            <div class="websearch-query">{ format!("\"{}\"", query) }</div>
        </div>
    }
}
