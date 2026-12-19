use super::super::claude_view::AssistantMessage;
use super::super::claude_view::{Citation, ContentBlock, ToolResultContent};
use super::super::shorten_model_name;
use super::media::render_image_source;
use super::tools::{
    render_code_execution_result, render_container_upload, render_mcp_tool_result,
    render_mcp_tool_use, render_server_tool_use, render_structured_block, render_unknown_block,
    render_web_search_result,
};
use crate::components::copy_button::CopyButton;
use crate::components::expandable::ExpandableText;
use crate::components::markdown::render_markdown_for_session;
use crate::components::tool_renderers::render_tool_use;
use crate::utils;
use shared::AssistantUsage as UsageInfo;
use uuid::Uuid;
use yew::prelude::*;

fn extract_ephemeral_cache(usage: &UsageInfo) -> (u64, u64) {
    usage
        .cache_creation
        .as_ref()
        .map(|cc| {
            (
                u64::from(cc.ephemeral_1h_input_tokens),
                u64::from(cc.ephemeral_5m_input_tokens),
            )
        })
        .unwrap_or((0, 0))
}

fn build_model_tooltip(model: &str, usage: Option<&UsageInfo>) -> String {
    let mut parts = vec![model.to_string()];
    if let Some(u) = usage {
        if let Some(tier) = &u.service_tier {
            parts.push(tier.clone());
        }
        if let Some(geo) = &u.inference_geo {
            parts.push(geo.clone());
        }
    }
    parts.join(" | ")
}

fn build_usage_tooltip(usage: Option<&UsageInfo>) -> String {
    usage
        .map(|u| {
            let mut tooltip = format!(
                "Input: {} | Output: {} | Cache read: {} | Cache created: {}",
                u.input_tokens,
                u.output_tokens,
                u.cache_read_input_tokens,
                u.cache_creation_input_tokens
            );
            let (e1h, e5m) = extract_ephemeral_cache(u);
            if e1h > 0 || e5m > 0 {
                tooltip.push_str(&format!(" | Ephemeral 1h: {} | Ephemeral 5m: {}", e1h, e5m));
            }
            tooltip
        })
        .unwrap_or_default()
}

pub(crate) fn assistant_label(model: &str) -> String {
    match shorten_model_name(model) {
        // Guard against unknown `claude-*` families shortening to a bare
        // vendor prefix, which would render as "Claude - claude".
        Some(short_name) if !short_name.eq_ignore_ascii_case("claude") => {
            format!("Claude - {short_name}")
        }
        _ => "Claude".to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AssistantCompletionState {
    Interrupted,
    Resumed,
}

impl AssistantCompletionState {
    /// Read completion metadata through claude-codes' typed contract. These
    /// flags live on each assistant frame, so keeping the affordance with the
    /// frame body also preserves it when consecutive frames share one card.
    fn for_message(msg: &AssistantMessage) -> Vec<Self> {
        let mut states = Vec::with_capacity(2);
        if msg.aborted == Some(true) {
            states.push(Self::Interrupted);
        }
        if msg.resumed_from_incomplete_thinking == Some(true) {
            states.push(Self::Resumed);
        }
        states
    }

    fn label(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Resumed => "resumed after truncation",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Interrupted => "Assistant response was interrupted before it completed",
            Self::Resumed => {
                "Assistant resumed an incomplete thinking block from the previous response"
            }
        }
    }

    fn class(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Resumed => "resumed",
        }
    }
}

fn render_completion_states(msg: &AssistantMessage) -> Html {
    html! {
        <div class="assistant-completion-states">
            { for AssistantCompletionState::for_message(msg).into_iter().map(|state| html! {
                <span
                    class={classes!("assistant-completion-badge", state.class())}
                    title={state.description()}
                    aria-label={state.description()}
                >
                    { state.label() }
                </span>
            }) }
        </div>
    }
}

/// Extract concatenated raw text from a list of content blocks.
/// Used for the message header copy button: pulls out text and thinking
/// blocks as markdown, ignoring tool_use/tool_result internals.
fn content_blocks_to_text(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&t.text);
            }
            ContentBlock::Thinking(th) => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str("<thinking>\n");
                out.push_str(&th.thinking);
                out.push_str("\n</thinking>");
            }
            _ => {}
        }
    }
    out
}

pub fn render_assistant_message(
    msg: &AssistantMessage,
    timestamp: Option<&str>,
    session_id: Uuid,
    on_claude_login: Option<Callback<()>>,
) -> Html {
    let blocks = msg.message.content.clone();

    let usage = msg.message.usage.as_ref();
    let model = msg.message.model.as_str();
    let is_truncated = msg.message.stop_reason.as_ref().map(|r| r.as_str()) == Some("max_tokens");

    let model_tooltip = build_model_tooltip(model, usage);
    let usage_tooltip = build_usage_tooltip(usage);
    let label = assistant_label(model);
    let copy_text = content_blocks_to_text(&blocks);

    html! {
        <div class="claude-message assistant-message">
            <div class="message-header" title={timestamp.unwrap_or_default().to_string()}>
                <span class="message-type-badge assistant" title={model_tooltip}>{ label }</span>
                if !copy_text.is_empty() {
                    <CopyButton text={copy_text} title="Copy assistant text" />
                }
                {
                    if is_truncated {
                        html! { <span class="truncated-badge" title="Response was cut off (max_tokens)">{ "truncated" }</span> }
                    } else {
                        html! {}
                    }
                }
                {
                    if let Some(u) = usage {
                        html! {
                            <span class="usage-badge" title={usage_tooltip}>
                                <span class="token-count">{ format!("{}↓ {}↑", u.input_tokens, u.output_tokens) }</span>
                            </span>
                        }
                    } else {
                        html! {}
                    }
                }
            </div>
            <div class="message-body">{ render_assistant_message_content(msg, session_id, on_claude_login).unwrap_or_default() }</div>
        </div>
    }
}

/// A Claude reply that is still streaming (see `ClaudeLiveTurn`): only the
/// blocks no durable `assistant` frame has delivered yet. `masked` means
/// secret redaction withheld deltas, so empty text blocks show a placeholder.
/// The streaming blocks of a live Claude message, one keyed part each, ready
/// to sit at the end of the reply's group body. Empty when nothing visible
/// is streaming yet.
pub fn render_live_assistant_parts(
    live: &claude_codes::io::LiveMessage,
    masked: bool,
    session_id: Uuid,
) -> Vec<Html> {
    use claude_codes::io::LiveContent;
    // Bodyless thinking is already represented by the purple token chip.
    live.live_blocks().filter(|(_, block)| {
        !matches!(&block.content, LiveContent::Thinking { thinking, .. } if !utils::is_non_blank(thinking))
    }).map(|(index, block)| {
        let key = format!("live-{}-{index}", live.api_message_id);
        let content = match &block.content {
        LiveContent::Text { text, .. } if text.is_empty() && masked => html! {
            <div class="assistant-text muted" title="Portal checks live text for secrets. Withheld text is resolved when the reply completes.">
                { "Streaming…" }
            </div>
        },
        LiveContent::Text { text, .. } => html! {
            <div class="assistant-text">{ render_markdown_for_session(text, session_id) }</div>
        },
        LiveContent::Thinking { thinking, .. } => html! {
            <div class="thinking-block">
                <span class="thinking-label">{ "thinking" }</span>
                <div class="thinking-content">{ crate::components::markdown::linkify_urls(thinking) }</div>
            </div>
        },
        // Until the arguments complete, show the named fields that have
        // streamed; the server releases only those, checked for secrets.
        LiveContent::ToolUse { name, partial_json, .. } => match block
            .tool_input()
            .filter(|input| input.as_object().is_none_or(|o| !o.is_empty()))
            .or_else(|| shared::tool_input_preview::decode_preview(name, partial_json))
        {
            Some(input) if name == "AskUserQuestion" => {
                crate::components::tool_renderers::render_live_askuserquestion(&input)
            }
            Some(input) => render_tool_use(name, &input),
            None => html! {
                <div class="tool-use live-tool-use">
                    <span class="tool-name">{ name.clone() }</span>
                    <span class="muted">{ " writing input…" }</span>
                    if !partial_json.is_empty() && !masked {
                        <pre class="tool-result-content">{ partial_json.clone() }</pre>
                    }
                </div>
            },
        },
        LiveContent::Other(block) => match serde_json::to_value(block).and_then(serde_json::from_value::<ContentBlock>) {
            Ok(view) => render_block(&view, session_id, None).unwrap_or_default(),
            Err(_) => html! { <span class="muted">{"Unrecognized live content block"}</span> },
        },
        };
        html! { <div {key} class="grouped-message-part live-part">{ content }</div> }
    }).collect()
}

/// The header label a live message's durable frames will carry, once its
/// `message_start` has named the model.
pub fn live_assistant_label(live: &claude_codes::io::LiveMessage) -> Option<String> {
    live.model.as_deref().map(assistant_label)
}

/// A live Claude message with no reply group to join (the first message of
/// a turn): the same card markup the group will have once it is durable.
pub fn render_live_assistant(
    live: &claude_codes::io::LiveMessage,
    masked: bool,
    session_id: Uuid,
) -> Html {
    let parts = render_live_assistant_parts(live, masked, session_id);
    if parts.is_empty() {
        return Html::default();
    }
    let label = assistant_label(live.model.as_deref().unwrap_or_default());
    html! {
        <div class="claude-message assistant-message live-assistant-message">
            <div class="message-header">
                <span class="message-type-badge assistant">{ label }</span>
            </div>
            <div class="message-body grouped-message-body">{ for parts }</div>
        </div>
    }
}

/// Durations below this are frame gaps, not thinking time, and aren't shown.
const MIN_SHOWN_THINKING_MS: u64 = 100;

/// `duration_ms` if it is long enough to be worth showing.
pub(crate) fn shown_thinking_duration(duration_ms: Option<u64>) -> Option<u64> {
    duration_ms.filter(|ms| *ms >= MIN_SHOWN_THINKING_MS)
}

/// A message that holds a single thinking block and nothing else.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BareThinking {
    /// The visible thinking text, trimmed; `None` when the model omitted it.
    pub text: Option<String>,
    pub duration_ms: Option<u64>,
}

/// `Some` when this message would render nothing but its thinking block: the
/// only block is thinking, and it has none of the other things
/// [`render_assistant_message_content`] shows (interrupted/resumed badges, an
/// API error, a sign-in action). Only such a message can join the thinking
/// line without losing anything.
pub(crate) fn bare_thinking(msg: &AssistantMessage) -> Option<BareThinking> {
    let nothing_else = AssistantCompletionState::for_message(msg).is_empty()
        && msg.api_error.is_none()
        && msg.error.is_none();
    match msg.message.content.as_slice() {
        [ContentBlock::Thinking(block)] if nothing_else => Some(BareThinking {
            text: utils::is_non_blank(&block.thinking)
                .then(|| trim_thinking(&block.thinking).to_string()),
            duration_ms: msg.thinking_duration_ms,
        }),
        _ => None,
    }
}

fn trim_thinking(text: &str) -> &str {
    text.trim_matches(['\r', '\n']).trim_end()
}

pub fn render_assistant_message_content(
    msg: &AssistantMessage,
    session_id: Uuid,
    on_claude_login: Option<Callback<()>>,
) -> Option<Html> {
    let login = super::errors::render_claude_login_action(
        msg.error
            .as_ref()
            .is_some_and(|error| error.as_str() == "authentication_failed")
            || msg.api_error.as_deref() == Some("stored_login_refused"),
        on_claude_login,
    );
    let completion_states = AssistantCompletionState::for_message(msg);
    let api_error = super::errors::render_assistant_api_error(msg);
    let content = if msg.api_error_origin.as_deref() == Some("first_party") && api_error.is_some() {
        // The stamp identifies the endpoint, not trusted markup from it.
        Some(
            html! { <div class="error-text">{ content_blocks_to_text(&msg.message.content) }</div> },
        )
    } else {
        render_content_blocks_with_thinking_duration(
            &msg.message.content,
            session_id,
            msg.thinking_duration_ms
                .filter(|_| matches!(msg.message.content.as_slice(), [ContentBlock::Thinking(_)])),
        )
    };
    if completion_states.is_empty() && content.is_none() && login.is_none() && api_error.is_none() {
        return None;
    }

    Some(html! {
        <>
            if !completion_states.is_empty() {
                { render_completion_states(msg) }
            }
            { api_error.unwrap_or_default() }
            { content.unwrap_or_default() }
            { login.unwrap_or_default() }
        </>
    })
}

/// Render a run of content blocks, returning `None` when *no* block produces
/// visible output (so callers can omit the surrounding wrapper/card entirely
/// rather than emit a spaced-but-empty element).
pub fn render_content_blocks(blocks: &[ContentBlock], session_id: Uuid) -> Option<Html> {
    render_content_blocks_with_thinking_duration(blocks, session_id, None)
}

fn render_content_blocks_with_thinking_duration(
    blocks: &[ContentBlock],
    session_id: Uuid,
    thinking_duration_ms: Option<u64>,
) -> Option<Html> {
    let rendered: Vec<Html> = blocks
        .iter()
        .filter_map(|block| render_block(block, session_id, thinking_duration_ms))
        .collect();
    (!rendered.is_empty()).then(|| html! { <>{ for rendered.into_iter() }</> })
}

/// Render one content block. `None` means the block renders nothing (e.g. a
/// tool result that returned no content) — the caller drops it rather than
/// emitting an empty box.
fn render_block(
    block: &ContentBlock,
    session_id: Uuid,
    thinking_duration_ms: Option<u64>,
) -> Option<Html> {
    let rendered = match block {
        ContentBlock::Text(t) => {
            html! {
                <div class="assistant-text">
                    { render_markdown_for_session(&t.text, session_id) }
                    { render_citations(&t.citations) }
                </div>
            }
        }
        ContentBlock::ToolUse(tu) => render_tool_use(&tu.name, &tu.input),
        ContentBlock::ToolResult(tr) => {
            let class = if tr.is_error.unwrap_or(false) {
                "tool-result error"
            } else {
                "tool-result"
            };
            match &tr.content {
                Some(ToolResultContent::Text(s)) => {
                    html! {
                        <div class={class}>
                            <ExpandableText full_text={s.clone()} max_len={crate::components::expandable::limits::TOOL_OUTPUT} class="tool-result-content" ansi=true />
                        </div>
                    }
                }
                Some(ToolResultContent::Structured(blocks)) => {
                    html! {
                        <div class={class}>
                            { for blocks.iter().map(|v| {
                                match serde_json::from_value::<crate::components::message_renderer::claude_view::ContentBlock>(v.clone()) {
                                    Ok(typed) => render_structured_block(&typed),
                                    Err(_) => {
                                        let json = serde_json::to_string_pretty(v).unwrap_or_default();
                                        html! { <pre class="tool-result-content">{ json }</pre> }
                                    }
                                }
                            }) }
                        </div>
                    }
                }
                // A tool result with no content renders nothing —
                // drop it instead of emitting an empty box.
                None => return None,
            }
        }
        ContentBlock::Image(img) => render_image_source(&img.source, None),
        ContentBlock::Thinking(th) => {
            let sig_title = if th.signature.is_empty() {
                "No signature on this thinking block.".to_string()
            } else {
                format!("Encrypted thinking signature:\n{}", th.signature)
            };
            html! {
                <div class="thinking-block claude-thinking-block">
                    <div class="thinking-heading">
                        <span class="thinking-label" title={sig_title}>{ "thinking" }</span>
                        if let Some(duration) = shown_thinking_duration(thinking_duration_ms) {
                            <span class="thinking-duration">{ format!("thought for {}", shared::fmt::format_duration(duration)) }</span>
                        }
                    </div>
                    if !utils::is_non_blank(&th.thinking) {
                        <div class="thinking-content muted" title="Thinking text was omitted by the model; the encrypted signature is preserved in the raw message.">
                            { "thinking omitted" }
                        </div>
                    } else {
                        <div class="thinking-content">{ crate::components::markdown::linkify_urls(trim_thinking(&th.thinking)) }</div>
                    }
                </div>
            }
        }
        ContentBlock::ServerToolUse(stu) => render_server_tool_use(&stu.name, &stu.input),
        ContentBlock::WebSearchToolResult(r) => render_web_search_result(&r.content),
        ContentBlock::CodeExecutionToolResult(r) => render_code_execution_result(&r.content),
        ContentBlock::McpToolUse(mtu) => {
            render_mcp_tool_use(&mtu.name, mtu.server_name.as_deref(), &mtu.input)
        }
        ContentBlock::McpToolResult(r) => {
            render_mcp_tool_result(&r.content, r.is_error.unwrap_or(false))
        }
        ContentBlock::ContainerUpload(upload) => render_container_upload(&upload.data),
        ContentBlock::Fallback(fb) => {
            // Typed model-fallback notice: the response switched
            // models mid-stream (e.g. overload fallback). Render
            // the from → to transition rather than a raw blob.
            html! {
                <div class="assistant-text model-fallback-notice">
                    { format!("Model fallback: {} → {}", fb.from.model, fb.to.model) }
                </div>
            }
        }
        ContentBlock::Unknown(value) => render_unknown_block(value),
    };
    Some(rendered)
}

fn render_citations(citations: &[Citation]) -> Html {
    if citations.is_empty() {
        return html! {};
    }
    html! {
        <div class="citation-list">
            { for citations.iter().enumerate().map(|(i, cite)| {
                let url = cite.url.as_deref().unwrap_or("#");
                let title = cite.title.as_deref()
                    .or(cite.cited_text.as_deref())
                    .or(cite.document_title.as_deref())
                    .unwrap_or("source");
                html! {
                    <a class="citation-link"
                       href={url.to_string()}
                       target="_blank"
                       rel="noopener noreferrer"
                       title={title.to_string()}>
                        { format!("[{}]", i + 1) }
                    </a>
                }
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(extra_fields: &str) -> AssistantMessage {
        let json = format!(
            r#"{{
                "type": "assistant",
                "message": {{
                    "id": "msg_test",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5-20250929",
                    "content": []
                }},
                "session_id": "01890000-0000-7000-8000-000000000001"
                {extra_fields}
            }}"#
        );
        serde_json::from_str(&json).expect("valid typed assistant fixture")
    }

    #[test]
    fn authentication_reply_offers_a_recovery_and_nothing_otherwise() {
        let failed = assistant(r#", "error": "authentication_failed""#);
        assert!(
            render_assistant_message_content(&failed, Uuid::nil(), Some(Callback::noop()))
                .is_some()
        );
        // Without the owner's callback it still says where to sign in.
        assert!(render_assistant_message_content(&failed, Uuid::nil(), None).is_some());
        assert!(render_assistant_message_content(
            &assistant(""),
            Uuid::nil(),
            Some(Callback::noop())
        )
        .is_none());
    }

    #[test]
    fn completion_states_distinguish_interrupted_and_resumed_frames() {
        let interrupted = assistant(r#", "aborted": true"#);
        assert_eq!(
            AssistantCompletionState::for_message(&interrupted),
            vec![AssistantCompletionState::Interrupted]
        );

        let resumed = assistant(r#", "resumed_from_incomplete_thinking": true"#);
        assert_eq!(
            AssistantCompletionState::for_message(&resumed),
            vec![AssistantCompletionState::Resumed]
        );
    }

    #[test]
    fn false_or_absent_completion_flags_do_not_mark_normal_frames() {
        let normal = assistant("");
        assert!(AssistantCompletionState::for_message(&normal).is_empty());

        let explicitly_false =
            assistant(r#", "aborted": false, "resumed_from_incomplete_thinking": false"#);
        assert!(AssistantCompletionState::for_message(&explicitly_false).is_empty());
    }

    #[test]
    fn both_typed_flags_are_preserved_when_present() {
        let message = assistant(r#", "aborted": true, "resumed_from_incomplete_thinking": true"#);
        assert_eq!(
            AssistantCompletionState::for_message(&message),
            vec![
                AssistantCompletionState::Interrupted,
                AssistantCompletionState::Resumed
            ]
        );
    }
    #[test]
    fn transcript_metadata_thinking_duration_only_attaches_to_its_thinking_frame() {
        let mut message = assistant(r#", "thinking_duration_ms": 12000"#);
        message.message.content = vec![serde_json::from_str(
            r#"{"type":"thinking","thinking":"\nreasoning\n\nnext step\n\n","signature":""}"#,
        )
        .unwrap()];
        let html = render_assistant_message_content(&message, Uuid::nil(), None).unwrap();
        assert!(super::super::visible_text(&html).contains("thought for 12.0s"));
        let text = super::super::visible_text(&html);
        assert!(text.contains("reasoning\n\nnext step"));
        assert!(!text.contains("next step\n"));
        message.thinking_duration_ms = None;
        let html = render_assistant_message_content(&message, Uuid::nil(), None).unwrap();
        assert!(!super::super::visible_text(&html).contains("thought for"));
    }
}
