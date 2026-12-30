use super::media::{render_audio_source, render_image_source, render_video_source};
use super::secret_access::SecretAccessRequestCard;
use crate::components::copy_button::CopyButton;
use crate::components::markdown::render_markdown_for_session;
use shared::PortalMessage;
use std::collections::HashMap;
use uuid::Uuid;
use yew::prelude::*;

pub fn render_portal_message(
    msg: &PortalMessage,
    timestamp: Option<&str>,
    session_id: Uuid,
    continuation_statuses: &HashMap<Uuid, String>,
    on_schedule_continuation: Callback<Uuid>,
) -> Html {
    if let Some(event) = agent_message_event(msg) {
        return render_agent_message_event(&event, timestamp, session_id);
    }

    let copy_text: String = msg
        .content
        .iter()
        .filter_map(|c| match c {
            shared::PortalContent::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    html! {
        <div class={classes!("claude-message", "portal-message", (!msg.automated).then_some("portal-activity"))}
             title={timestamp.unwrap_or_default().to_string()}>
            if msg.automated {
                <div class="message-header">
                    <span class="message-type-badge portal">{ "Automated" }</span>
                    if !copy_text.is_empty() {
                        <CopyButton text={copy_text.clone()} title="Copy portal text" />
                    }
                </div>
            }
            <div class="message-body">
                if !msg.automated && !copy_text.is_empty() {
                    <span class="portal-activity-copy"><CopyButton text={copy_text} title="Copy portal text" /></span>
                }
                { render_portal_message_content(msg, session_id, continuation_statuses, on_schedule_continuation) }
            </div>
        </div>
    }
}

pub fn render_portal_message_content(
    msg: &PortalMessage,
    session_id: Uuid,
    continuation_statuses: &HashMap<Uuid, String>,
    on_schedule_continuation: Callback<Uuid>,
) -> Html {
    html! { <>{ for msg.content.iter().map(|content| render_portal_content(content, session_id, continuation_statuses, on_schedule_continuation.clone())) }</> }
}

fn render_portal_content(
    content: &shared::PortalContent,
    session_id: Uuid,
    continuation_statuses: &HashMap<Uuid, String>,
    on_schedule_continuation: Callback<Uuid>,
) -> Html {
    match content {
        shared::PortalContent::Text { text } => render_markdown_for_session(text, session_id),
        // Hidden by `group_messages`; only present in older transcripts.
        shared::PortalContent::ConnectionCycle { .. } => html! {},
        shared::PortalContent::Image {
            media_type,
            data,
            file_path,
            file_size,
            source_type,
        } => {
            let source = crate::claude_adapter::ImageSource {
                source_type: crate::claude_adapter::ImageSourceType::from(
                    source_type.as_deref().unwrap_or("base64"),
                ),
                media_type: crate::claude_adapter::MediaType::from(media_type.as_str()),
                data: data.clone(),
            };
            let filename = file_path
                .as_deref()
                .and_then(|p| p.rsplit('/').next())
                .map(|s| s.to_string());
            html! {
                <>
                    { render_portal_image_header(file_path.as_deref(), *file_size) }
                    { render_image_source(&source, filename) }
                </>
            }
        }
        shared::PortalContent::Video {
            media_type,
            data,
            file_path,
            file_size,
            ..
        } => {
            let filename = file_path
                .as_deref()
                .and_then(|p| p.rsplit('/').next())
                .map(|s| s.to_string());
            html! {
                <>
                    { render_portal_image_header(file_path.as_deref(), *file_size) }
                    { render_video_source(media_type, data, filename) }
                </>
            }
        }
        shared::PortalContent::Audio {
            media_type,
            data,
            file_path,
            file_size,
        } => {
            let filename = file_path
                .as_deref()
                .and_then(|p| p.rsplit('/').next())
                .map(|s| s.to_string());
            html! {
                <>
                    { render_portal_image_header(file_path.as_deref(), *file_size) }
                    { render_audio_source(media_type, data, filename) }
                </>
            }
        }
        shared::PortalContent::Figure {
            file_path,
            file_size,
            width_px,
            height_px,
            title,
            alt,
            poster_base64,
            ..
        } => {
            html! {
                <>
                    { render_portal_image_header(file_path.as_deref(), *file_size) }
                    <super::media::LegacyFigureViewer
                        width_px={*width_px}
                        height_px={*height_px}
                        title={title.clone()}
                        alt={alt.clone()}
                        poster_base64={poster_base64.clone()}
                    />
                </>
            }
        }
        shared::PortalContent::Reminder { title, body } => {
            html! { <PortalReminder title={title.clone()} body={body.clone()} session_id={session_id} /> }
        }
        shared::PortalContent::Document {
            markdown,
            file_path,
            file_size,
            title,
            collapsed,
        } => html! {
            <PortalDocument
                markdown={markdown.clone()}
                file_path={file_path.clone().map(AttrValue::from)}
                file_size={*file_size}
                title={title.clone().map(AttrValue::from)}
                collapsed={*collapsed}
                session_id={session_id}
            />
        },
        shared::PortalContent::ContinuationPrompt {
            continuation_id,
            reset_at,
            status,
            source_message,
            reason,
        } => render_continuation_prompt(
            *continuation_id,
            reset_at,
            continuation_statuses
                .get(continuation_id)
                .map(String::as_str)
                .unwrap_or(status),
            source_message,
            reason,
            on_schedule_continuation,
        ),
        shared::PortalContent::AgentMessage { text, .. } => {
            render_markdown_for_session(text, session_id)
        }
        shared::PortalContent::SecretDepositProposal { request_id } => {
            html! { <super::secret_deposit::SecretDepositCard key={format!("{session_id}:{request_id}")} request_id={*request_id} {session_id}/> }
        }
        shared::PortalContent::SecretAccessGroup { request_id } => html! {
            <SecretAccessRequestCard key={format!("{session_id}:{request_id}")} request_id={*request_id} {session_id} grouped={true}/>
        },
        shared::PortalContent::ScheduleAccessRequest { request_id } => {
            html! {<super::schedule_access::ScheduleCard key={format!("{session_id}:{request_id}")} {session_id} id={*request_id}/>}
        }
        shared::PortalContent::SecretAccessRequest { request_id } => html! {
            <SecretAccessRequestCard key={format!("{session_id}:{request_id}")} request_id={*request_id} {session_id}/>
        },
        shared::PortalContent::SecretDrop { path, file_size } => {
            let name = path.rsplit('/').next().unwrap_or("secret file");
            html! {
                <div class="portal-secret-drop">
                    <span aria-hidden="true">{ "🔒" }</span>
                    <span>{ name }</span>
                    <span class="portal-secret-drop-size">
                        { format!("{} bytes · contents not stored in chat", file_size) }
                    </span>
                </div>
            }
        }
    }
}

fn agent_label(agent_type: &str) -> &'static str {
    agent_type
        .parse::<shared::AgentType>()
        .map(|agent| agent.display_name())
        .unwrap_or("agent")
}

pub(crate) fn render_agent_message_from_source(
    from_session_id: &Uuid,
    from_agent_type: &str,
    text: &str,
    timestamp: Option<&str>,
    session_id: Uuid,
) -> Html {
    let event = AgentMessageEvent {
        from_agent_type: from_agent_type.to_string(),
        from_session_id: from_session_id.to_string(),
        text: text.to_string(),
    };
    render_agent_message_event_card(&event, timestamp, session_id)
}

fn render_agent_message_event_card(
    event: &AgentMessageEvent,
    timestamp: Option<&str>,
    session_id: Uuid,
) -> Html {
    let short = event
        .from_session_id
        .split('-')
        .next()
        .unwrap_or(&event.from_session_id);
    let label = agent_label(&event.from_agent_type);
    let reply_reminder = agent_message_reply_reminder(event);
    html! {
        <div class="claude-message user-message other-agent-message agent-message-event">
            <div class="message-header" title={timestamp.unwrap_or_default().to_string()}>
                <span class="message-type-badge other-agent"
                    title={format!("Message from {label} session {}", event.from_session_id)}>
                    { format!("Message from {label} ({short})") }
                </span>
                <CopyButton text={event.text.clone()} title="Copy message" />
            </div>
            <div class="message-body">
                { render_agent_message_body(&event.text, session_id) }
                {
                    reply_reminder
                        .as_deref()
                        .map(crate::components::markdown::render_system_reminder)
                        .unwrap_or_default()
                }
            </div>
        </div>
    }
}

fn agent_message_reply_reminder(event: &AgentMessageEvent) -> Option<String> {
    let reply = shared::agent_message_reply_reminder(&event.from_session_id);
    let has_non_base_reminder = shared::system_reminder::split_system_reminders(&event.text)
        .iter()
        .any(|segment| {
            matches!(
                segment,
                shared::system_reminder::Segment::Reminder(body)
                    if !shared::system_reminder::is_base_portal_instructions(body)
            )
        });
    (!has_non_base_reminder).then_some(reply)
}

pub(crate) fn render_agent_message_body(text: &str, session_id: Uuid) -> Html {
    if let Some(notice) = crate::components::split_upload_notice(text) {
        return super::user::render_upload_notice(&notice, session_id);
    }
    html! {
        <div class="user-text">
            { render_markdown_for_session(&text.replace('\n', "  \n"), session_id) }
        </div>
    }
}

pub(crate) fn portal_text(msg: &PortalMessage) -> String {
    msg.content
        .iter()
        .filter_map(|content| match content {
            shared::PortalContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentMessageEvent {
    pub(crate) from_agent_type: String,
    pub(crate) from_session_id: String,
    pub(crate) text: String,
}

pub(crate) fn agent_message_event(msg: &PortalMessage) -> Option<AgentMessageEvent> {
    let [shared::PortalContent::AgentMessage {
        from_agent_type,
        from_session_id,
        text,
    }] = msg.content.as_slice()
    else {
        return None;
    };

    Some(AgentMessageEvent {
        from_agent_type: from_agent_type.clone(),
        from_session_id: from_session_id.clone(),
        text: text.clone(),
    })
}

pub(crate) fn agent_message_event_from_agent_facing_text(text: &str) -> Option<AgentMessageEvent> {
    let text = text.trim_start();
    let rest = text.strip_prefix("[message from ")?;
    let (header, body) = rest.split_once("]\n")?;
    let mut parts = header.split_whitespace();
    let from_agent_type = parts.next()?.to_string();
    let from_session_id = parts.next()?.to_string();
    if parts.next().is_some() || from_session_id.parse::<Uuid>().is_err() {
        return None;
    }

    // The reminder bumper is deliberately NOT stripped here any more: it flows
    // through `MarkdownView`, which collapses `<system-reminder>` blocks into a
    // clickable bar. Dropping it hid the "reply to that agent" instruction the
    // recipient was acting on, which made inter-agent behavior hard to explain
    // from the transcript alone.
    let text = body.trim_end().to_string();
    if text.is_empty() {
        return None;
    }

    Some(AgentMessageEvent {
        from_agent_type,
        from_session_id,
        text,
    })
}

pub(crate) fn render_agent_message_event(
    event: &AgentMessageEvent,
    timestamp: Option<&str>,
    session_id: Uuid,
) -> Html {
    render_agent_message_event_card(event, timestamp, session_id)
}

fn render_continuation_prompt(
    continuation_id: Uuid,
    reset_at: &str,
    status: &str,
    source_message: &str,
    reason: &str,
    on_schedule_continuation: Callback<Uuid>,
) -> Html {
    let overloaded = reason == shared::CONTINUATION_REASON_OVERLOADED;
    let terminal = overloaded
        || matches!(
            status,
            "scheduled" | "scheduling" | "fired" | "dropped" | "failed"
        );
    let status_class = status.to_string();
    // Overload retries are auto-scheduled (no user click), so the button is a
    // passive status pill and its wording reflects the retry, not a limit reset.
    let button_label = if overloaded {
        match status {
            "fired" => "Retried",
            "dropped" => "Retry dropped",
            "failed" => "Retry failed",
            _ => "Auto-retrying",
        }
    } else {
        match status {
            "scheduled" => "Scheduled",
            "scheduling" => "Scheduling...",
            "fired" => "Continued",
            "dropped" => "Dropped",
            "failed" => "Failed",
            _ => "Continue 2 min after limit lifts",
        }
    };
    let title = if overloaded {
        "Provider overloaded — auto-retrying"
    } else {
        "Claude session limit reached"
    };
    let onclick = {
        let on_schedule_continuation = on_schedule_continuation.clone();
        Callback::from(move |_: MouseEvent| {
            on_schedule_continuation.emit(continuation_id);
        })
    };

    html! {
        <div class="continuation-card">
            <div class="continuation-copy">
                <div class="continuation-title">{ title }</div>
                if !overloaded {
                    <div class="continuation-detail">{ format_continuation_label(reset_at) }</div>
                }
                if !source_message.is_empty() {
                    <div class="continuation-source">{ source_message }</div>
                }
            </div>
            <button
                type="button"
                class={classes!("continuation-button", status_class)}
                disabled={terminal}
                {onclick}
            >
                { button_label }
            </button>
        </div>
    }
}

fn format_continuation_label(reset_at: &str) -> String {
    let ms = js_sys::Date::parse(reset_at);
    if ms.is_nan() {
        return format!(
            "Limit resets at {}; continuation runs 2 minutes later",
            reset_at
        );
    }
    let reset_date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms));
    let reset_local = reset_date
        .to_locale_string("default", &js_sys::Object::new())
        .as_string()
        .unwrap_or_else(|| reset_at.to_string());
    let continue_date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms + 120_000.0));
    let continue_local = continue_date
        .to_locale_string("default", &js_sys::Object::new())
        .as_string()
        .unwrap_or_else(|| "2 minutes later".to_string());
    format!(
        "Limit resets at {}; continuation runs at {}",
        reset_local, continue_local
    )
}

#[derive(Properties, PartialEq)]
struct PortalReminderProps {
    title: AttrValue,
    body: AttrValue,
    session_id: Uuid,
}

/// Collapsed-by-default "Portal features reminder" block. Header is always
/// visible; clicking it toggles the markdown body open/closed.
#[function_component(PortalReminder)]
fn portal_reminder(props: &PortalReminderProps) -> Html {
    let expanded = use_state(|| false);
    let on_toggle = {
        let expanded = expanded.clone();
        Callback::from(move |_: MouseEvent| expanded.set(!*expanded))
    };
    let header_class = if *expanded {
        "portal-reminder-header expanded"
    } else {
        "portal-reminder-header"
    };
    html! {
        <div class="portal-reminder">
            <button type="button" class={header_class} onclick={on_toggle}>
                <span class="portal-reminder-icon">{ "ⓘ" }</span>
                <span class="portal-reminder-title">{ &*props.title }</span>
                <span class="portal-reminder-toggle">{ if *expanded { "▾" } else { "▸" } }</span>
            </button>
            if *expanded {
                <div class="portal-reminder-body">
                    { render_markdown_for_session(&props.body, props.session_id) }
                </div>
            }
        </div>
    }
}

/// A document longer than this many lines starts clipped, with "Show all".
const DOCUMENT_FOLD_LINES: usize = 40;

#[derive(Properties, PartialEq)]
struct PortalDocumentProps {
    markdown: AttrValue,
    file_path: Option<AttrValue>,
    file_size: u64,
    title: Option<AttrValue>,
    collapsed: bool,
    session_id: Uuid,
}

/// The file name a document is downloaded as: the shown file's name, or
/// `document.md`.
fn document_download_name(file_path: Option<&str>) -> String {
    file_path
        .and_then(|path| path.rsplit(['/', '\\']).next())
        .filter(|name| !name.is_empty())
        .unwrap_or("document.md")
        .to_string()
}

/// A Markdown document shown with `agent-portal show <file>.md`. The header
/// names it and folds the card; the body is the document rendered like any
/// portal Markdown, clipped behind "Show all" when long.
#[function_component(PortalDocument)]
fn portal_document(props: &PortalDocumentProps) -> Html {
    let open = use_state(|| !props.collapsed);
    let show_all = use_state(|| false);
    let on_toggle = {
        let open = open.clone();
        Callback::from(move |_: MouseEvent| open.set(!*open))
    };
    let on_show_all = {
        let show_all = show_all.clone();
        Callback::from(move |_: MouseEvent| show_all.set(true))
    };
    let heading = props
        .title
        .clone()
        .or_else(|| props.file_path.clone())
        .unwrap_or_else(|| AttrValue::from("Document"));
    let long = props.markdown.lines().count() > DOCUMENT_FOLD_LINES;
    let clipped = long && !*show_all;
    let download_href = format!(
        "data:text/markdown;charset=utf-8,{}",
        String::from(js_sys::encode_uri_component(&props.markdown))
    );
    html! {
        <div class="portal-document">
            <div class="portal-document-header">
                <button type="button" class="portal-document-toggle" onclick={on_toggle}
                    aria-expanded={(*open).to_string()}>
                    <span class="portal-document-chevron">{ if *open { "▾" } else { "▸" } }</span>
                    <span class="portal-document-title">{ heading }</span>
                </button>
                if props.title.is_some() {
                    if let Some(path) = &props.file_path {
                        <span class="portal-document-path">{ path }</span>
                    }
                }
                <span class="tool-meta">{ crate::utils::format_file_size(props.file_size) }</span>
                <CopyButton text={props.markdown.clone()} title="Copy Markdown" />
                <a class="portal-document-download" href={download_href}
                    download={document_download_name(props.file_path.as_deref())}
                    title="Download .md">{ "⤓" }</a>
            </div>
            if *open {
                <div class={classes!("portal-document-body", clipped.then_some("clipped"))}>
                    { render_markdown_for_session(&props.markdown, props.session_id) }
                </div>
                if clipped {
                    <button type="button" class="portal-document-show-all" onclick={on_show_all}>
                        { "Show all" }
                    </button>
                }
            }
        </div>
    }
}

fn render_portal_image_header(file_path: Option<&str>, file_size: Option<u64>) -> Html {
    let Some(path) = file_path else {
        return html! {};
    };
    html! {
        <div class="tool-use-header">
            <span class="tool-icon">{ "\u{1f5bc}\u{fe0f}" }</span>
            <span class="read-file-path">{ path }</span>
            {
                if let Some(size) = file_size {
                    html! { <span class="tool-meta">{ crate::utils::format_file_size(size) }</span> }
                } else {
                    html! {}
                }
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_message_content() -> Vec<shared::PortalContent> {
        vec![shared::PortalContent::AgentMessage {
            from_agent_type: "claude".to_string(),
            from_session_id: "11111111-1111-1111-1111-111111111111".to_string(),
            text: "hello from stale proxy".to_string(),
        }]
    }

    #[test]
    fn agent_message_event_reads_typed_portal_event_content() {
        let msg = PortalMessage::with_content(agent_message_content());

        let event = agent_message_event(&msg).expect("event");

        assert_eq!(event.from_agent_type, "claude");
        assert_eq!(
            event.from_session_id,
            "11111111-1111-1111-1111-111111111111"
        );
        assert_eq!(event.text, "hello from stale proxy");
    }

    #[test]
    fn base_instructions_do_not_hide_the_agent_reply_reminder() {
        let event = AgentMessageEvent {
            from_agent_type: "codex".to_string(),
            from_session_id: "11111111-1111-1111-1111-111111111111".to_string(),
            text: "hello\n\n<system-reminder>\nAgent Portal version 2.15.16.\n</system-reminder>"
                .to_string(),
        };

        assert!(agent_message_reply_reminder(&event).is_some());
    }

    #[test]
    fn existing_agent_reply_reminder_is_not_duplicated() {
        let from_session_id = "11111111-1111-1111-1111-111111111111";
        let reply = shared::agent_message_reply_reminder(from_session_id);
        let event = AgentMessageEvent {
            from_agent_type: "codex".to_string(),
            from_session_id: from_session_id.to_string(),
            text: format!("hello\n\n<system-reminder>\n{reply}\n</system-reminder>"),
        };

        assert!(agent_message_reply_reminder(&event).is_none());
    }

    #[test]
    fn agent_message_event_ignores_plain_portal_text() {
        let msg = PortalMessage::with_content(vec![shared::PortalContent::Text {
            text: "[message from claude 1111]\nbody".to_string(),
        }]);

        assert!(agent_message_event(&msg).is_none());
    }

    #[test]
    fn agent_message_event_from_agent_facing_text_keeps_reminder_for_the_bar() {
        let event = agent_message_event_from_agent_facing_text(
            "[message from codex e2d342f5-68c6-4134-a5d8-63cb4afcee9e]\n\
Will do.\n\n\
<system-reminder>\n\
This message came from another agent.\n\
</system-reminder>",
        )
        .expect("event");

        assert_eq!(event.from_agent_type, "codex");
        assert_eq!(
            event.from_session_id,
            "e2d342f5-68c6-4134-a5d8-63cb4afcee9e"
        );
        // The bumper is retained, not stripped: `MarkdownView` collapses it
        // into a clickable system-reminder bar, so keeping it preserves the
        // instruction the recipient acted on instead of hiding it.
        assert!(event.text.starts_with("Will do."));
        assert!(event.text.contains("<system-reminder>"));
        assert!(agent_message_reply_reminder(&event).is_none());
    }

    #[test]
    fn typed_agent_message_adds_reply_reminder_for_synthetic_echoes() {
        let event = AgentMessageEvent {
            from_agent_type: "claude".to_string(),
            from_session_id: "11111111-1111-1111-1111-111111111111".to_string(),
            text: "hello from typed display event".to_string(),
        };

        let reminder = agent_message_reply_reminder(&event).expect("reply reminder");
        assert!(reminder.contains("Reply to that agent, not the user"));
        assert!(reminder.contains("agent-portal message send 11111111"));
    }

    #[test]
    fn agent_message_event_from_agent_facing_text_rejects_malformed_header() {
        assert!(agent_message_event_from_agent_facing_text("[message from codex]\nhi").is_none());
        assert!(
            agent_message_event_from_agent_facing_text("[message from codex not-a-uuid]\nhi")
                .is_none()
        );
    }
}
