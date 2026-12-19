//! Claude Session Library
//!
//! Claude-specific backend for [`session_lib`]: defines [`ClaudeAgent`] (the
//! per-agent dispatch type) and the `claude_io_task` that owns the `claude`
//! CLI process. The proxy connection loop that drives every agent lives in
//! `session_lib::proxy_session`.

pub mod agent;
pub mod auth;
mod effort;
pub mod io_task;
pub mod login;
mod spawn;
pub mod strings;
mod tool_reminders;
pub mod transcript;

pub use agent::ClaudeAgent;
pub use spawn::{claude_cli_args, claude_supports_prompt_suggestions};
pub use tool_reminders::{add_portal_tool_reminders, PortalToolReminders};
pub use transcript::{claude_transcript_id, claude_transcript_status, TranscriptStatus};

// Convenience re-exports so existing consumers don't all have to add
// `session-lib` to their Cargo.toml just to grab the basics.
pub use session_lib::buffer::{BufferedOutput, OutputBuffer};
pub use session_lib::error::SessionError;
pub use session_lib::io::{PermissionResponse, SessionEvent};
pub use session_lib::output_buffer;
pub use session_lib::session::Session;
pub use session_lib::snapshot::{PendingPermission, SessionConfig, SessionSnapshot};

// Re-export claude_codes types that appear in our public API.
pub use claude_codes::io::PermissionSuggestion;
pub use claude_codes::{ClaudeOutput, Permission};
