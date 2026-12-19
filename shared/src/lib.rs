use serde::{Deserialize, Serialize};
#[cfg(test)]
use uuid::Uuid;

pub mod claude_cost;
pub mod claude_effort;

pub mod build_info;

/// Launcher capability advertised by versions that honor
/// `ServerToLauncher::LaunchSession.create_worktree`.
pub const LAUNCHER_CAPABILITY_CREATE_WORKTREE: &str = "launch.create_worktree";
/// Launcher capability advertised by versions that create and conservatively
/// clean launcher-owned scratch worktrees.
pub const LAUNCHER_CAPABILITY_SCRATCH_WORKTREE: &str = "launch.scratch_worktree";
/// Launcher supports policy-gated child launches and passes session-bound
/// credentials to the child agent process.
pub const LAUNCHER_CAPABILITY_CLI_SPAWN: &str = "launcher.cli_spawn";
/// Launcher capability advertised by versions that can resolve local agent
/// state and fork a session on the source host.
pub const LAUNCHER_CAPABILITY_FORK_SESSION: &str = "launch.fork_session";
/// History recovery preflight and durable native/context launch recipes.
pub const LAUNCHER_CAPABILITY_HISTORY_RESTORE: &str = "session.history_restore_v1";

/// Codex discovery/import using the native app-server API.
pub const LAUNCHER_CAPABILITY_IMPORT_CODEX: &str = "session.import_codex_v1";
/// Restoring an archived Claude/Codex session by re-binding its native
/// conversation (`ServerToLauncher::PrepareSessionRestore`).
pub const LAUNCHER_CAPABILITY_RESTORE_SESSION: &str = "session.restore_v1";

/// Launcher supports inventory and per-session plugin skill selection.
pub const LAUNCHER_CAPABILITY_SESSION_PLUGINS: &str = "session.plugins";

/// Launcher capability advertised by versions that honor
/// `ServerToLauncher::Restart` (restart the process without updating the binary).
pub const LAUNCHER_CAPABILITY_RESTART: &str = "launcher.restart";

/// Launcher capability advertised by versions that understand
/// `ServerToLauncher::LauncherHeartbeatAck`. The backend only echoes heartbeat
/// acks to launchers that advertise this, so older launchers never see an
/// undecodable frame (#1366).
pub const LAUNCHER_CAPABILITY_RUN_SCHEDULED_TASK: &str = "launcher.run_scheduled_task";
pub const LAUNCHER_CAPABILITY_HEARTBEAT_ACK: &str = "launcher.heartbeat_ack";
/// Launcher capability advertised by versions that answer
/// `ServerToLauncher::Summarize` with a one-shot cheap-model call.
pub const LAUNCHER_CAPABILITY_SUMMARIZE: &str = "launcher.summarize_v1";
/// Backend supports fresh human checkpoint decisions and has enabled them.
pub const SERVER_CAPABILITY_HUMAN_CHECKPOINTS: &str = "server.managed_human_checkpoints_v1";
/// Backend capability advertised in `LauncherRegisterAck`: the backend
/// accepts `LauncherToServer::SystemStats` frames between heartbeats, so a
/// launcher may report resource usage every few seconds instead of only on
/// the 30 s heartbeat. Launchers never send the frame without seeing it.
pub const SERVER_CAPABILITY_SYSTEM_STATS: &str = "server.system_stats";
pub const SERVER_CAPABILITY_DURABLE_LAUNCH: &str = "server.durable_launch";
pub const SERVER_CAPABILITY_CONTINUATION_RECEIPTS: &str = "server.continuation_receipts";
pub const SERVER_CAPABILITY_SCHEDULED_INPUT_RECEIPTS: &str = "server.scheduled_input_receipts";

/// Default git-worktree branch shape for unnamed worktree launches:
/// `session-<YYYYMMDD-HHMMSS>`. Single source of truth shared by the backend
/// (which mints the display name before the launcher runs) and the launcher
/// (which falls back to it when no branch is supplied), so the two can never
/// drift apart and leave the rail showing a name that matches no branch.
pub const WORKTREE_BRANCH_PREFIX: &str = "session-";
/// `chrono` format string for [`WORKTREE_BRANCH_PREFIX`] timestamps.
pub const WORKTREE_BRANCH_TIME_FORMAT: &str = "%Y%m%d-%H%M%S";

/// Tokyo-Night data-visualization palette shared by charts, sparklines, and
/// terminal colors. CSS theme tokens remain in the stylesheets where the
/// browser can resolve them directly.
pub mod palette {
    pub const ACCENT_BLUE: &str = "#7aa2f7";
    pub const ACCENT_GREEN: &str = "#9ece6a";
    pub const ACCENT_RED: &str = "#f7768e";
    pub const ACCENT_ORANGE: &str = "#e0af68";
    pub const ACCENT_PURPLE: &str = "#bb9af7";
    pub const ACCENT_TEAL: &str = "#7dcfff";
    pub const MUTED_GRAY: &str = "#565f89";
    pub const TEXT_LIGHT: &str = "#c0caf5";
}

/// Proxy capability advertised by versions that can open the dedicated binary
/// data-plane socket for port forwarding (#1506).
///
/// The backend mints a `RegisterAck.tunnel_data_ticket` only for proxies that
/// advertise this, and routes tunnel bytes over the data plane only while such
/// a socket is registered — so a proxy that never advertises it (or whose data
/// socket has dropped) transparently keeps the JSON-over-control-socket path.
///
/// Implies [`TunnelSizing::V1`] (16 KiB frames / 64 KiB window). A proxy that
/// also supports larger frames advertises [`PROXY_CAPABILITY_TUNNEL_BINARY_V2`]
/// *in addition*, never instead — so a v1 backend still recognizes it (#1511).
pub const PROXY_CAPABILITY_TUNNEL_BINARY_V1: &str = "session.tunnel_binary_v1";

/// Proxy capability advertised by versions that can use the larger
/// [`TunnelSizing::V2`] profile on the binary data plane (#1511).
///
/// The 16 KiB/64 KiB v1 sizing was chosen when tunnel bytes shared the control
/// socket; on the dedicated data plane it is the throughput limiter, but the
/// frame size and credit window are a cross-version contract — the receiver
/// closes any stream whose frame exceeds the agreed `max_chunk`, and both ends
/// seed credit from the agreed `initial_window`. So the larger sizing can't be a
/// constant bump: it is negotiated. The backend picks
/// [`TunnelSizing::V2`] only when the proxy advertises this, and echoes the
/// agreed profile in `RegisterAck.tunnel_sizing`. A v2 proxy still advertises
/// [`PROXY_CAPABILITY_TUNNEL_BINARY_V1`] too, so a v1 backend keeps working.
pub const PROXY_CAPABILITY_TUNNEL_BINARY_V2: &str = "session.tunnel_binary_v2";

// Proxy token types in separate module
pub mod codex_errors;
pub mod codex_media;
pub mod proxy_tokens;
pub use proxy_tokens::*;

// Typed WebSocket endpoint definitions
pub mod endpoints;
pub use endpoints::*;

// Portal metadata sidecar helpers
pub mod message_metadata;
pub use message_metadata::{content_value_or_fallback, created_at_iso, display_at_iso};

// Media-type policy shared by the `agent-portal show` CLI and backend
pub mod media;

/// serde default for continuation `reason` fields: pre-`reason` wire payloads
/// (older launchers/backends) deserialize as a usage-limit continuation, the
/// only kind that existed before overload auto-retry.
pub(crate) fn default_continuation_reason() -> String {
    CONTINUATION_REASON_LIMIT.to_string()
}

// Protocol constants shared between backend and proxy
pub mod protocol;

// String/number formatting helpers shared between frontend and native crates
pub mod fmt;

// Blank-string guard shared between frontend and native crates
pub mod strings;

/// What secret redaction puts in place of a masked value. Streaming deltas
/// can't be matched piecewise, so while rules apply every delta's text
/// arrives as exactly this string; live views show a placeholder instead.
pub const SECRET_MASK: &str = "[secret redacted]";

// Poison-tolerant std Mutex locking shared between native crates
pub mod sync;

// HTTP<->WebSocket scheme helpers shared between frontend and native crates
pub mod urls;

// Timezone canonicalization (abbreviation -> IANA) shared across crates
pub mod timezone;

// ISO timestamp normalization (timezone-less → UTC)
pub mod time;

// `<system-reminder>` splitting, shared by the frontend renderer (collapse to
// a bar) and backend text classification (strip before summarizing)
pub mod render_budget;

pub mod system_reminder;

// Live previews of selected Claude tool argument fields
pub mod tool_input_preview;

// Substantive-user-message detection (the history viewer's "User msgs" count)
pub mod user_messages;

// Compact model-version extraction for the session-pill watermark
pub mod model_version;
pub use model_version::{compact_model_version, context_window_for};

// API client types and trait
pub mod api;
pub mod audit;
pub mod live_preview;
pub mod local_frame;

/// Consumer-specific views of the plugin manifest format.
pub mod plugin_manifest;
pub use api::{
    format_bytes_short, requires_fresh_human_decision, AgentSessionInfo, AgentSessionsResponse,
    CodexPermissionInput, ErrorMessage, LaunchSpec, ModelUsage, ModelUsageEntry,
    NetworkApprovalContext, SendAgentMessageRequest, SendAgentMessageResponse, ServiceKind,
    ServiceStats, SystemSample, TurnMetrics, TurnMetricsResponse, WorktreeMode,
};
pub use local_frame::{LocalFrame, UserFrame, ERROR_MESSAGE_TYPE};

/// Default backend URL based on build profile.
/// Release builds point to `wss://txcl.io`, debug builds to `ws://localhost:3000`.
pub fn default_backend_url() -> &'static str {
    if cfg!(debug_assertions) {
        "ws://localhost:3000"
    } else {
        "wss://txcl.io"
    }
}

// Re-export claude-codes types for frontend message parsing
pub use claude_codes::io::{
    Citation, ContentBlock, ImageBlock, ImageSource, ImageSourceType, MediaType,
    PermissionSuggestion, TextBlock, ThinkingBlock, ToolResultBlock, ToolResultContent,
    ToolUseBlock,
};

// Re-export claude-codes output types for typed parsing.
pub use claude_codes::io::{
    AnthropicError, AssistantMessage, AssistantUsage, CommandLifecycleMessage,
    CommandLifecycleState, ConversationResetMessage, MessageContent, RateLimitEvent, ResultMessage,
    ServerToolUse, SystemMessage, SystemSubtype, TaskNotificationMessage, TaskProgressMessage,
    TaskStartedMessage, TaskStatus, TaskType, TaskUsage, UserMessage,
};
pub use claude_codes::CacheCreationDetails;
pub use claude_codes::ClaudeOutput;
pub use claude_codes::FastModeDisabledReason;

// Re-export typed tool-input types so frontend renderers can match on enum
// variants instead of poking at JSON field names.
pub use claude_codes::tool_inputs::{
    AskUserQuestionInput, BashInput, EditInput, GlobInput, GrepInput, MultiEditInput,
    MultiEditOperation, Question, QuestionOption, ReadInput, TaskInput, TodoItem, TodoStatus,
    TodoWriteInput, ToolInput, WebFetchInput, WebSearchInput, WriteInput,
};
pub use claude_codes::{AllowedPrompt, ExitPlanModeInput};

/// Returns true when a system message marks the END of a context compaction.
///
/// The CLI uses several spellings depending on version and code path, so this
/// helper centralizes the predicate. Callers should use this instead of
/// inlining the disjunction.
pub fn is_compaction_boundary(sys: &SystemMessage) -> bool {
    sys.is_compact_boundary()
        || matches!(
            sys.subtype.as_str(),
            "compaction" | "context_compaction" | "summary"
        )
}

mod agent;
pub use agent::*;

mod session;
pub use session::*;

mod portal_message;
pub use portal_message::*;

// ============================================================================
// Device Flow Types (shared between backend and proxy)
// ============================================================================

/// Response from device flow polling
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum DevicePollResponse {
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "complete")]
    Complete {
        access_token: String,
        user_id: String,
        user_email: String,
    },
    #[serde(rename = "expired")]
    Expired,
    #[serde(rename = "denied")]
    Denied,
}

// ============================================================================
// App Configuration (served to frontend)
// ============================================================================

/// Application configuration returned by /api/config endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Transport major and support for the browser Hello/HelloAck handshake.
    /// Missing means a legacy v1 server; a failed config fetch is not legacy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    /// Custom title for the app (displayed in top bar)
    /// Defaults to "Agent Portal" if not configured; override with APP_TITLE env var
    pub app_title: String,
    /// Backend server version string (e.g. "1.3.24")
    pub server_version: String,
    /// Short git commit hash of the running server (#1386). `#[serde(default)]`
    /// so an older backend that omits it degrades to empty (frontend hides it).
    #[serde(default)]
    pub git_hash: String,
    /// Build/deploy timestamp of the running server, Pacific time (#1386).
    #[serde(default)]
    pub build_time: String,
    /// When set, replaces the marketing splash page with a minimal login page
    /// displaying this text as the heading. Set via SPLASH_TEXT env var.
    #[serde(default)]
    pub splash_text: Option<String>,
    /// Whether the long-term session archive is enabled
    /// (`PORTAL_SESSION_ARCHIVE_BACKEND`). Drives history-aware UI copy:
    /// closing a session preserves archived history only when this is true.
    #[serde(default)]
    pub archive_enabled: bool,
    /// Login providers this deploy has credentials for, in the order they
    /// should be offered (`"google"`, `"github"`). The splash page renders one
    /// button per entry, so a provider without credentials is never shown — a
    /// button that always 404s is worse than no button.
    ///
    /// Empty in dev mode, where login is bypassed entirely.
    #[serde(default)]
    pub auth_providers: Vec<String>,
    /// Whether the server can transcribe audio itself. When false the frontend
    /// keeps using the browser's Web Speech API, which is why this is a
    /// capability flag rather than a provider name — the client only needs to
    /// know which capture path to take.
    #[serde(default)]
    pub stt_enabled: bool,
}

#[cfg(test)]
mod agent_install_serde_tests {
    use super::*;

    fn install(agent_type: AgentType, sandbox_ok: Option<bool>) -> AgentInstall {
        AgentInstall {
            agent_type,
            installed: true,
            resolved_path: Some("/usr/bin/x".to_string()),
            version: Some("1.0".to_string()),
            sandbox_ok,
            login: AgentLoginStatus::Unknown,
        }
    }

    /// Agents with no sandbox concept must serialize EXACTLY as before the
    /// field existed — absent, not `null`. Otherwise every existing
    /// AgentInstall consumer sees a new key.
    #[test]
    fn sandbox_ok_absent_from_claude_and_codex_json() {
        for agent in [AgentType::Claude, AgentType::Codex] {
            let json = serde_json::to_value(install(agent, None)).unwrap();
            assert!(
                json.get("sandbox_ok").is_none(),
                "{agent:?} JSON must not carry a sandbox_ok key: {json}"
            );
        }
    }

    /// Muse carries the field when it has something to say.
    #[test]
    fn sandbox_ok_present_for_muse_when_known() {
        let json = serde_json::to_value(install(AgentType::Muse, Some(false))).unwrap();
        assert_eq!(json["sandbox_ok"], serde_json::json!(false));
    }

    /// Payloads written by an older launcher (no such key) still parse.
    #[test]
    fn old_payload_without_sandbox_ok_deserializes() {
        let old = serde_json::json!({
            "agent_type": "claude",
            "installed": true,
            "version": "1.0",
            "login": {"state": "unknown"}
        });
        let parsed: AgentInstall = serde_json::from_value(old).unwrap();
        assert_eq!(parsed.sandbox_ok, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_figure_controls_are_typed_and_backward_compatible() {
        let legacy = concat!(
            r#"{"type":"figure","media_type":"application/vnd.rizzma.figure","#,
            r#""data":"/api/media/example","schema":3,"renderer_version":"1.11.0","#,
            r#""width_px":640,"height_px":480}"#
        );
        let parsed: PortalContent = serde_json::from_str(legacy).expect("legacy figure");
        let PortalContent::Figure {
            controls,
            controls_unsupported,
            ..
        } = parsed
        else {
            panic!("figure content");
        };
        assert!(controls.is_empty());
        assert!(!controls_unsupported);

        let control = PortableFigureControl {
            label: "wavelength".to_string(),
            min: 0.6,
            max: 3.0,
            default: 1.5,
            step: Some(0.1),
        };
        let encoded = serde_json::to_string(&control).expect("serialize control");
        let decoded: PortableFigureControl =
            serde_json::from_str(&encoded).expect("deserialize control");
        assert_eq!(decoded, control);
    }

    #[test]
    fn agent_login_status_defaults_to_unknown_and_round_trips() {
        // Older launcher omits `login` → must deserialize as Unknown, not a
        // false "signed out".
        let legacy = r#"{"agent_type":"claude","installed":true}"#;
        let probe: AgentInstall = serde_json::from_str(legacy).expect("legacy probe");
        assert_eq!(probe.login, AgentLoginStatus::Unknown);

        let signed_in = AgentLoginStatus::LoggedIn {
            label: Some("matt@exclosure.io".into()),
            plan: Some("max".into()),
            via: None,
        };
        let round: AgentLoginStatus =
            serde_json::from_str(&serde_json::to_string(&signed_in).unwrap()).unwrap();
        assert_eq!(round, signed_in);
    }

    #[test]
    fn login_presentable_round_trips_both_shapes() {
        for p in [
            LoginPresentable::AuthUrl {
                url: "https://claude.ai/oauth?x=1".into(),
            },
            LoginPresentable::DeviceCode {
                user_code: "ABCD-1234".into(),
                verification_url: "https://auth.openai.com/device".into(),
            },
        ] {
            let round: LoginPresentable =
                serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
            assert_eq!(round, p);
        }
    }

    #[test]
    fn login_outcome_pending_omits_nothing_load_bearing() {
        let pending = AgentLoginOutcome {
            done: false,
            success: false,
            message: None,
        };
        let round: AgentLoginOutcome =
            serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        assert_eq!(round, pending);
        assert!(!round.done);
    }

    #[test]
    fn session_mode_serde_and_default() {
        // Lowercase wire form round-trips.
        assert_eq!(
            serde_json::to_string(&SessionMode::Fresh).unwrap(),
            r#""fresh""#
        );
        assert_eq!(
            serde_json::to_string(&SessionMode::Continue).unwrap(),
            r#""continue""#
        );
        assert_eq!(
            serde_json::from_str::<SessionMode>(r#""continue""#).unwrap(),
            SessionMode::Continue
        );
        // Default is Fresh so omitted/older payloads keep today's behavior.
        assert_eq!(SessionMode::default(), SessionMode::Fresh);
        assert_eq!("fresh".parse::<SessionMode>().unwrap(), SessionMode::Fresh);
    }

    #[test]
    fn continuation_prompt_reason_defaults_to_limit_on_old_wire() {
        // Wire-compat: a payload from a pre-`reason` backend omits the field; it
        // must deserialize as a usage-limit card, not fail or render as overload.
        let json = r#"{"type":"continuationprompt","continuation_id":"11111111-1111-1111-1111-111111111111","reset_at":"2026-07-16T00:00:00Z","status":"pending","source_message":"hi"}"#;
        let parsed: PortalContent = serde_json::from_str(json).expect("deserialize");
        let PortalContent::ContinuationPrompt { reason, .. } = parsed else {
            panic!("expected ContinuationPrompt");
        };
        assert_eq!(reason, CONTINUATION_REASON_LIMIT);
    }

    #[test]
    fn continuation_prompt_reason_roundtrips_overloaded() {
        let msg = PortalMessage::continuation_prompt(
            uuid::Uuid::nil(),
            "2026-07-16T00:00:00Z".to_string(),
            "scheduled".to_string(),
            "src".to_string(),
            CONTINUATION_REASON_OVERLOADED.to_string(),
        );
        let json = serde_json::to_string(&msg).expect("serialize");
        let back: PortalMessage = serde_json::from_str(&json).expect("deserialize");
        let PortalContent::ContinuationPrompt { reason, .. } = &back.content[0] else {
            panic!("expected ContinuationPrompt");
        };
        assert_eq!(reason, CONTINUATION_REASON_OVERLOADED);
    }

    #[test]
    fn continuation_config_reason_defaults_to_limit_on_old_wire() {
        // Older launchers/backends omit `reason` on ContinuationConfig; default
        // to limit so the launcher keeps applying the usual reset skew.
        let json = r#"{"id":"11111111-1111-1111-1111-111111111111","session_id":"22222222-2222-2222-2222-222222222222","reset_at":"2026-07-16T00:00:00Z","prompt":"go"}"#;
        let cfg: ContinuationConfig = serde_json::from_str(json).expect("deserialize");
        assert_eq!(cfg.reason, CONTINUATION_REASON_LIMIT);
    }

    #[test]
    fn session_status_serialization() {
        assert_eq!(SessionStatus::Active.as_str(), "active");
        assert_eq!(SessionStatus::Inactive.as_str(), "inactive");
        assert_eq!(SessionStatus::Disconnected.as_str(), "disconnected");
        assert_eq!(SessionStatus::Replaced.as_str(), "replaced");

        let json = serde_json::to_string(&SessionStatus::Active).unwrap();
        assert_eq!(json, "\"active\"");

        let replaced: SessionStatus = serde_json::from_str("\"replaced\"").unwrap();
        assert_eq!(replaced, SessionStatus::Replaced);
    }

    #[test]
    fn agent_type_display_names_are_capitalized() {
        // `display_name` is the single source of truth for the human label;
        // it must stay the capitalized wire name for every variant.
        for agent in [
            AgentType::Claude,
            AgentType::Codex,
            AgentType::Muse,
            AgentType::Antigravity,
        ] {
            let wire = agent.as_str();
            let mut expected = String::from(&wire[..1].to_ascii_uppercase());
            expected.push_str(&wire[1..]);
            assert_eq!(agent.display_name(), expected);
        }
        assert_eq!(AgentType::Claude.display_name(), "Claude");
        assert_eq!(AgentType::Codex.display_name(), "Codex");
        assert_eq!(AgentType::Muse.display_name(), "Muse");
        assert_eq!(AgentType::Antigravity.display_name(), "Antigravity");
    }

    #[test]
    fn short_session_id_strips_dashes_and_caps_at_eight_hex_chars() {
        assert_eq!(
            short_session_id("12345678-0000-0000-0000-000000000000"),
            "12345678"
        );
        assert_eq!(short_session_id("abcdef123456"), "abcdef12");
    }

    #[test]
    fn short_uuid_matches_short_session_id_without_intermediate_string() {
        for raw in [
            "12345678-0000-0000-0000-000000000000",
            "abcdef12-3456-7890-abcd-ef1234567890",
            "00000000-0000-0000-0000-000000000000",
        ] {
            let id = Uuid::parse_str(raw).expect("valid uuid");
            assert_eq!(short_uuid(&id), short_session_id(raw));
            assert_eq!(short_uuid(&id).len(), SHORT_SESSION_ID_LEN);
        }
        assert_eq!(
            short_uuid(&Uuid::parse_str("12345678-0000-0000-0000-000000000000").expect("valid")),
            "12345678"
        );
    }

    #[test]
    fn short_session_id_passes_non_uuid_input_through_untouched() {
        // Slicing these to 8 chars could cut mid-token; the caller shows the
        // whole id instead.
        assert_eq!(short_session_id("abc"), "abc");
        assert_eq!(short_session_id("not-a-uuid!"), "not-a-uuid!");
    }

    #[test]
    fn normalize_uuid_prefix_trims_strips_dashes_and_lowercases() {
        assert_eq!(
            normalize_uuid_prefix("  abcdef12-0000  ").as_deref(),
            Some("abcdef120000")
        );
        assert_eq!(
            normalize_uuid_prefix("ABCDEF12").as_deref(),
            Some("abcdef12")
        );
    }

    #[test]
    fn normalize_uuid_prefix_rejects_empty_and_non_hex() {
        assert_eq!(normalize_uuid_prefix(""), None);
        assert_eq!(normalize_uuid_prefix("  --  "), None);
        // Inner whitespace survives the trim, so it fails the hex check.
        assert_eq!(normalize_uuid_prefix("ab cd"), None);
        assert_eq!(normalize_uuid_prefix("xyz"), None);
    }

    #[test]
    fn uuid_matches_prefix_accepts_dashed_uppercase_padded_prefix() {
        let id = Uuid::from_u128(0xabcdef12_0000_0000_0000_000000000000);
        assert!(uuid_matches_prefix(&id, "abcdef12"));
        assert!(uuid_matches_prefix(&id, "ABCDEF12-0000"));
        assert!(uuid_matches_prefix(&id, "  abcdef12  "));
        assert!(!uuid_matches_prefix(&id, "abcdef99"));
        assert!(!uuid_matches_prefix(&id, ""));
        assert!(!uuid_matches_prefix(&id, "xyz"));
    }

    #[test]
    fn agent_type_parse_or_default_tolerates_garbage() {
        // Every variant parses (case-insensitively); unknown/empty input
        // falls back to the default (Claude), matching the old
        // `parse().unwrap_or(_)` behavior at every DB read site.
        assert_eq!(AgentType::parse_or_default("claude"), AgentType::Claude);
        assert_eq!(AgentType::parse_or_default("codex"), AgentType::Codex);
        assert_eq!(AgentType::parse_or_default("muse"), AgentType::Muse);
        assert_eq!(AgentType::parse_or_default("Muse"), AgentType::Muse);
        assert_eq!(
            AgentType::parse_or_default("antigravity"),
            AgentType::Antigravity
        );
        assert_eq!(
            AgentType::parse_or_default("localharness"),
            AgentType::Antigravity
        );
        assert_eq!(AgentType::parse_or_default("bogus"), AgentType::Claude);
        assert_eq!(AgentType::parse_or_default(""), AgentType::Claude);
    }

    #[test]
    fn session_role_wire_and_capabilities() {
        assert_eq!(SessionRole::Owner.as_str(), "owner");
        assert_eq!(SessionRole::Editor.as_str(), "editor");
        assert_eq!(SessionRole::Viewer.as_str(), "viewer");

        assert!(SessionRole::Owner.can_manage_members());
        assert!(SessionRole::Owner.can_mutate());
        assert!(SessionRole::Editor.can_mutate());
        assert!(!SessionRole::Editor.can_manage_members());
        assert!(!SessionRole::Viewer.can_mutate());

        assert!(SessionRole::Editor.is_assignable_member_role());
        assert!(SessionRole::Viewer.is_assignable_member_role());
        assert!(!SessionRole::Owner.is_assignable_member_role());

        let json = serde_json::to_string(&SessionRole::Editor).unwrap();
        assert_eq!(json, "\"editor\"");
        assert_eq!(
            serde_json::from_str::<SessionRole>("\"owner\"").unwrap(),
            SessionRole::Owner
        );
        assert_eq!(
            " viewer ".parse::<SessionRole>().unwrap(),
            SessionRole::Viewer
        );

        // UI select parsing falls back to `unwrap_or_default()` — pin that the
        // default is Viewer so a bad option value can never escalate a role.
        assert_eq!(SessionRole::default(), SessionRole::Viewer);
    }

    #[test]
    fn agent_message_round_trips_to_agent_facing_text() {
        // This is the exact envelope→text conversion behind the inter-agent
        // raw-JSON render bug (#1123/#1124): a single AgentMessage content
        // becomes the bracketed "[message from …]" prefix the agent reads.
        let msg = PortalMessage::agent_message(
            "codex".to_string(),
            "12345678-0000-0000-0000-000000000000".to_string(),
            "hello there".to_string(),
        );
        let text = msg.agent_facing_text().expect("agent-facing text");
        assert!(text
            .starts_with("[message from codex 12345678-0000-0000-0000-000000000000]\nhello there"));
        assert!(text.contains("Reply to that agent, not the user."));
        assert!(text.contains("agent-portal message send 12345678 \"your reply\""));
    }

    #[test]
    fn non_agent_message_has_no_agent_facing_text() {
        // Plain text / image / reminder envelopes have no agent-facing form;
        // returning None keeps them on the normal display path.
        assert!(PortalMessage::text("just text".to_string())
            .agent_facing_text()
            .is_none());
        assert!(
            PortalMessage::reminder("title".to_string(), "body".to_string())
                .agent_facing_text()
                .is_none()
        );
    }

    #[test]
    fn multi_content_message_has_no_agent_facing_text() {
        // The match requires *exactly one* AgentMessage content; a mixed or
        // multi-block envelope must not be mistaken for an inter-agent message.
        let msg = PortalMessage::with_content(vec![
            PortalContent::AgentMessage {
                from_agent_type: "codex".to_string(),
                from_session_id: "id".to_string(),
                text: "a".to_string(),
            },
            PortalContent::Text {
                text: "trailing".to_string(),
            },
        ]);
        assert!(msg.agent_facing_text().is_none());
    }

    #[test]
    fn message_role_as_str_matches_serde_encoding() {
        let roles = [
            MessageRole::System,
            MessageRole::Assistant,
            MessageRole::User,
            MessageRole::Result,
            MessageRole::Error,
            MessageRole::Portal,
            MessageRole::Unknown,
        ];
        for role in roles {
            // Display / as_str must agree with the serde wire encoding.
            let json = serde_json::to_string(&role).unwrap();
            assert_eq!(json, format!("\"{}\"", role.as_str()));
            assert_eq!(role.to_string(), role.as_str());
            // from_type_str round-trips every known encoding.
            assert_eq!(MessageRole::from_type_str(role.as_str()), role);
        }
        // Unrecognized strings fall back to Unknown.
        assert_eq!(
            MessageRole::from_type_str("not-a-role"),
            MessageRole::Unknown
        );
        assert_eq!(MessageRole::from_type_str(""), MessageRole::Unknown);
    }

    #[test]
    fn portal_message_serializes_with_portal_tag() {
        let msg = PortalMessage::text("hello".to_string());
        let json = msg.to_json();
        assert_eq!(json["type"], "portal");
        assert_eq!(json["content"][0]["type"], "text");
        assert_eq!(json["content"][0]["text"], "hello");

        let custom = PortalMessage::with_content(vec![PortalContent::Reminder {
            title: "t".to_string(),
            body: "b".to_string(),
        }]);
        assert_eq!(custom.message_type, PortalMessage::MESSAGE_TYPE);
        assert_eq!(custom.to_json()["type"], "portal");
    }

    #[test]
    fn portal_agent_message_serializes_and_has_agent_facing_text() {
        let msg = PortalMessage::agent_message(
            "codex".to_string(),
            "12345678-0000-0000-0000-000000000000".to_string(),
            "hello from another agent".to_string(),
        );
        let json = msg.to_json();
        assert_eq!(json["type"], "portal");
        assert_eq!(json["content"][0]["type"], "agent_message");
        assert_eq!(json["content"][0]["from_agent_type"], "codex");
        assert_eq!(json["content"][0]["text"], "hello from another agent");
        let text = msg.agent_facing_text().expect("agent-facing text");
        assert!(text.starts_with(
            "[message from codex 12345678-0000-0000-0000-000000000000]\nhello from another agent"
        ));
        assert!(text.contains("agent-portal message send 12345678 \"your reply\""));
    }

    #[test]
    fn secret_drop_agent_text_contains_only_metadata() {
        let secret = "super-secret-token";
        let msg = PortalMessage::with_content(vec![PortalContent::SecretDrop {
            path: "/tmp/portal-drop-123".to_string(),
            file_size: secret.len() as u64,
        }]);
        let serialized = serde_json::to_string(&msg).unwrap();
        let agent_text = msg.agent_facing_text().unwrap();
        assert!(!serialized.contains(secret));
        assert!(!agent_text.contains(secret));
        assert!(agent_text.contains("/tmp/portal-drop-123"));
        assert!(agent_text.contains("without printing"));
    }

    #[test]
    fn compact_boundary_uses_sdk_summary_stats_aliases() {
        let json = serde_json::json!({
            "type": "system",
            "subtype": "compact_boundary",
            "session_id": "session-1",
            "compact_metadata": { "pre_tokens": 2000, "trigger": "auto" },
            "content": "summarized earlier context",
            "message_count": 7,
            "duration_ms": 1234
        });
        let output: ClaudeOutput = serde_json::from_value(json).unwrap();
        let ClaudeOutput::System(system) = output else {
            panic!("expected system output");
        };

        let compact = system.as_compact_boundary().expect("compact boundary");
        assert_eq!(
            compact.summary.as_deref(),
            Some("summarized earlier context")
        );
        assert_eq!(compact.leaf_message_count, Some(7));
        assert_eq!(compact.duration_ms, Some(1234));
    }
}

#[cfg(test)]
mod install_command_tests {
    use super::*;

    /// Claude uses Anthropic's native installer — per-user, bundles its own
    /// runtime — because `npm install -g` fails on stock hosts (node < 22
    /// and a root-owned global prefix). The args are static (no
    /// interpolation, no injection surface) and the whole line is rendered
    /// for the user to confirm before it runs.
    #[test]
    fn claude_install_is_the_native_installer_and_displays_verbatim() {
        let cmd = AgentType::Claude.install_command();
        assert_eq!(cmd.program, "bash");
        assert_eq!(
            cmd.display(),
            "bash -c curl -fsSL https://claude.ai/install.sh | bash"
        );
        assert!(
            cmd.display().contains("claude.ai/install.sh"),
            "the confirm modal must show the remote script being piped"
        );
    }

    /// Muse ships only an installer script at 0.1.0 — no npm/Homebrew
    /// package — so its install command is the same `bash -c` pattern.
    #[test]
    fn muse_install_is_the_vendor_script_and_displays_verbatim() {
        let cmd = AgentType::Muse.install_command();
        assert_eq!(cmd.program, "bash");
        assert_eq!(
            cmd.display(),
            "bash -c curl -fsSL https://dev.meta.ai/install.sh | bash"
        );
        assert!(
            cmd.display().contains("dev.meta.ai/install.sh"),
            "the confirm modal must show the remote script being piped"
        );
    }

    /// Codex stays on npm (no vendor curl installer; the package bundles a
    /// native binary) but installs per-user into `~/.local`, so it needs no
    /// root on hosts whose global npm prefix is root-owned. npm is spawned
    /// directly, and the displayed line is a runnable shell command.
    #[test]
    fn codex_installs_per_user_with_npm() {
        let cmd = AgentType::Codex.install_command();
        assert_eq!(cmd.program, "npm");
        assert_eq!(
            cmd.display(),
            "npm install -g --prefix ~/.local @openai/codex"
        );
    }

    /// Windows keeps npm's own per-user global prefix, which is on PATH; the
    /// other agents use the same command everywhere.
    #[test]
    fn windows_keeps_the_default_codex_prefix() {
        assert_eq!(
            AgentType::Codex.windows_install_command().display(),
            "npm install -g @openai/codex"
        );
        assert_eq!(
            AgentType::Claude.windows_install_command(),
            AgentType::Claude.install_command()
        );
    }

    #[test]
    fn antigravity_installs_localharness_from_python_wheel() {
        let cmd = AgentType::Antigravity.install_command();
        assert_eq!(cmd.program, "bash");
        assert!(cmd.display().contains("google-antigravity"));
        assert!(cmd.display().contains("localharness"));
    }
}

#[cfg(test)]
mod agent_type_parse_roundtrip {
    use super::*;

    /// The backend stores `agent_type` as a string and parses it back with
    /// `.parse().unwrap_or(Claude)` in nine places. If `"muse"` failed to
    /// parse, every muse session would silently be treated as Claude —
    /// a data-integrity bug with no error anywhere. This pins the round
    /// trip for every variant so adding one can't reintroduce that.
    #[test]
    fn every_agent_type_round_trips_through_its_string_form() {
        for agent in [
            AgentType::Claude,
            AgentType::Codex,
            AgentType::Muse,
            AgentType::Antigravity,
        ] {
            let s = agent.as_str();
            let parsed: AgentType = s.parse().unwrap_or_else(|_| {
                panic!("{s} must parse back; the backend's unwrap_or(Claude) would mask it")
            });
            assert_eq!(parsed, agent, "{s} round trip");
        }
    }
}

/// Launcher supports typed, host-local plugin management.
pub const LAUNCHER_CAPABILITY_PLUGINS: &str = "plugins.manage.v1";
