//! Rendering functions for each message type, one module per message family.

mod antigravity;
mod assistant;
mod errors;
mod lifecycle;
mod lightbox_gesture;
mod media;
mod portal;
mod result;
mod schedule_access;
mod secret_access;
mod secret_deposit;
mod system;
mod tools;
mod user;

pub(crate) use antigravity::push_tool_snapshot;
pub(crate) use antigravity::render_antigravity_turn_parts;
pub use antigravity::{render_antigravity_frame, render_antigravity_frame_content};
pub(crate) use assistant::assistant_label;
pub(crate) use assistant::{bare_thinking, shown_thinking_duration, BareThinking};
pub use assistant::{
    live_assistant_label, render_assistant_message, render_assistant_message_content,
    render_content_blocks, render_live_assistant, render_live_assistant_parts,
};
pub use errors::{render_error_message, render_local_error, render_rate_limit_event};
pub(crate) use lifecycle::{command_wakeup_label, render_command_wakeup};
pub(crate) use portal::{
    agent_message_event_from_agent_facing_text, portal_text, render_agent_message_body,
    render_agent_message_event, render_agent_message_from_source, render_portal_message,
    render_portal_message_content,
};
pub use result::render_result_message;
pub(crate) use secret_access::CredentialPromptHost;
pub use system::{render_conversation_reset, render_system_message};
pub use user::{
    render_optimistic_user_message, render_optimistic_user_message_content, render_user_message,
    render_user_message_content,
};

#[cfg(test)]
pub(super) fn visible_text(node: &yew::Html) -> String {
    use yew::virtual_dom::VNode;
    match node {
        VNode::VText(text) => text.text.to_string(),
        VNode::VTag(tag) => tag.children().map(visible_text).unwrap_or_default(),
        VNode::VList(children) => children
            .iter()
            .map(visible_text)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}
