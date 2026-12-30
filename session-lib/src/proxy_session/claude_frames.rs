//! Claude wire-frame builders shared by the proxy loop and `claude_io_task`.
//!
//! The connection loop synthesizes Claude user echoes for scheduled and Wiggum
//! inputs and learns `/clear` conversation rotations from Claude frames; the
//! Claude I/O task uses the same builders for its stdin writes and transcript
//! echoes. They live here so both sides share one definition.

use claude_codes::{ClaudeInput, ClaudeOutput};
use uuid::Uuid;

pub fn claude_user_input(text: String, session_id: Uuid, automated: bool) -> ClaudeInput {
    let mut input = ClaudeInput::user_message(text, session_id);
    if let ClaudeInput::User(user) = &mut input {
        user.text_not_typed = automated.then_some(true);
    }
    input
}

pub fn automated_user_echo_value(text: String, session_id: Uuid) -> serde_json::Value {
    let ClaudeInput::User(user) = claude_user_input(text, session_id, true) else {
        return serde_json::Value::Null;
    };
    serde_json::to_value(ClaudeOutput::User(user)).unwrap_or_default()
}

pub fn claude_user_echo_value(text: String, session_id: Uuid) -> serde_json::Value {
    let input = claude_user_input(text, session_id, false);
    let ClaudeInput::User(user) = input else {
        return serde_json::Value::Null;
    };
    serde_json::to_value(ClaudeOutput::User(user)).unwrap_or_default()
}

/// The rotated conversation id carried by a frame, or `None` while claude is
/// still on the portal session's own id.
///
/// This is the *capture* half of the `/clear` handoff, the counterpart to
/// `claude_session_lib::claude_transcript_id`'s *use* half. `/clear` makes the
/// same claude process re-init onto a new conversation, and from that point
/// every frame carries the new id — which is the successor identity.
/// Deliberately reads the frame's own `session_id` and **not** the
/// `conversation_reset` frame's `new_conversation_id`: that field was measured
/// live (claude-codes #316) to match no session and no transcript on disk, and
/// is never referenced again.
pub fn diverged_conversation_id(frame_session_id: Option<&str>, portal_id: Uuid) -> Option<Uuid> {
    frame_session_id
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| *id != portal_id)
}
