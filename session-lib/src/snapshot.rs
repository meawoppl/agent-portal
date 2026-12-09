//! Session snapshot types for persistence

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

use crate::buffer::BufferedOutput;

#[derive(Clone)]
pub struct PortalCredentials {
    pub backend_url: String,
    pub token: String,
}

impl std::fmt::Debug for PortalCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortalCredentials")
            .field("backend_url", &self.backend_url)
            .field("token", &"[redacted]")
            .finish()
    }
}

/// Configuration for creating a session
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionConfig {
    /// Negotiated for this launch; a persisted snapshot cannot enable it.
    #[serde(skip)]
    pub managed_human_checkpoints: bool,
    /// Ephemeral containment wrapper; never resume a deleted wrapper from disk.
    #[serde(skip)]
    pub runtime_command: Option<PathBuf>,
    /// Kernel memory.events for this run, excluded from durable snapshots.
    #[serde(skip)]
    pub memory_events_path: Option<PathBuf>,
    /// Archived reference context. Folded into the first real input after a
    /// process start, never sent as a turn of its own or rearmed by /clear.
    #[serde(default)]
    pub recovery_context: Option<String>,
    /// Runtime-only identity for agent-originated Portal operations. Never
    /// persisted in snapshots or emitted by Debug.
    #[serde(skip)]
    pub portal_credentials: Option<PortalCredentials>,
    /// A change to the session's context posted while it runs (its plugins
    /// changed), folded into the next real input. Live state, never persisted.
    #[serde(skip)]
    pub context_updates: crate::ContextInbox,
    /// Unique session identifier
    pub session_id: Uuid,
    /// Working directory for the Claude session
    pub working_directory: PathBuf,
    /// Human-readable session name
    pub session_name: String,
    /// Whether to resume an existing Claude session (vs create new)
    pub resume: bool,
    /// Optional path to claude binary (defaults to "claude" in PATH)
    pub claude_path: Option<PathBuf>,
    /// Extra arguments to pass to the claude CLI
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Optional session-scoped plugin skill reminder appended to the Portal
    /// reminder for agents without a native plugin skill loader.
    #[serde(default)]
    pub plugin_skill_reminder: Option<String>,
    /// Whether Muse should disable tool approval and sandboxing and trust the
    /// workspace. Ignored by other agents and safe by default.
    #[serde(default)]
    pub muse_yolo: bool,
    /// Which agent CLI to use
    #[serde(default)]
    pub agent_type: shared::AgentType,
    /// Codex thread id from a prior incarnation of this session, learned
    /// from `thread.started` on first launch and persisted by the proxy.
    /// Consumed by the codex io-task: when `resume == true` and this is
    /// `Some`, call `thread/resume` to re-attach to the app-server's
    /// existing thread context rather than starting a fresh one.
    /// Ignored by the claude path, which has its own equivalent in
    /// [`claude_conversation_id`](Self::claude_conversation_id).
    #[serde(default)]
    pub codex_thread_id: Option<String>,
    /// Require a saved native thread mapping. Set for imported/restored
    /// conversations. A known thread's resume failure always stops; an ordinary
    /// unmapped session can be a never-launched reconcile target and starts
    /// fresh with an explicit notice rather than claiming native continuity.
    #[serde(default)]
    pub codex_require_resume: bool,
    /// Claude's *current* conversation id, learned from its output stream and
    /// persisted by the launcher — the claude-side counterpart to
    /// [`codex_thread_id`](Self::codex_thread_id).
    ///
    /// Resume used to pass `session_id` straight to `--resume`, which is only
    /// correct while claude's conversation id still equals the portal's. `/clear`
    /// rolls claude onto a new conversation, so from that point the portal id
    /// names the *pre-clear* transcript and every later resume — crash recovery,
    /// launcher reconcile, pause/resume, a service restart — silently reinstated
    /// the conversation as it was before the clear, discarding everything since.
    ///
    /// When set, this is what `--resume` gets. `None` means the session has not
    /// diverged (or predates this field), and `session_id` remains correct.
    #[serde(default)]
    pub claude_conversation_id: Option<Uuid>,
    /// Source portal session for a fork. Fork metadata seeds only the first
    /// spawn attempt; the launcher must clear all three fork fields after that
    /// attempt. `resume == false` alone is not a durable first-launch marker:
    /// transcript rotation paths also set it false, while backend reconciliation
    /// can set it true before a never-launched desired session first registers.
    /// Muse does not implement fork semantics and must be capability-gated out.
    /// Claude emits this via `--resume <source> --fork-session --session-id
    /// <new>`. The launcher/API layer added by #1457 must preflight that the
    /// Claude source transcript exists before constructing this config.
    #[serde(default)]
    pub fork_from_session_id: Option<Uuid>,
    /// Source app-server thread for a Codex fork. Resolved launcher-side from
    /// `fork_from_session_id` because Codex thread ids are not backend data.
    /// Used only on the first launch; relaunches resume `codex_thread_id`.
    #[serde(default)]
    pub codex_fork_from_thread_id: Option<String>,
    /// Source *conversation* for a claude fork, resolved launcher-side from
    /// `fork_from_session_id`. Same reason as `claude_conversation_id`: if the
    /// source was `/clear`ed, its portal id names the pre-clear transcript, so
    /// forking it branches from history the user can no longer see.
    #[serde(default)]
    pub claude_fork_from_conversation_id: Option<Uuid>,
    /// Optional inclusive Codex fork cut. Claude only supports whole history.
    /// Like the source thread, this is ignored on resume launches.
    #[serde(default)]
    pub codex_fork_last_turn_id: Option<String>,
}

/// A pending permission request that hasn't been responded to
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPermission {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<serde_json::Value>,
    /// Unique request identifier (string format from Claude)
    pub request_id: String,
    /// Name of the tool requesting permission
    pub tool_name: String,
    /// Tool input parameters
    pub input: serde_json::Value,
    /// When the request was received
    pub requested_at: DateTime<Utc>,
}

impl SessionConfig {
    pub fn portal_environment(&self) -> [(&'static str, String); 2] {
        let (url, token) = self
            .portal_credentials
            .as_ref()
            .map(|c| (c.backend_url.clone(), c.token.clone()))
            .unwrap_or_default();
        [
            ("PORTAL_SESSION_BACKEND", url),
            ("PORTAL_SESSION_TOKEN", token),
        ]
    }
}

/// Serializable session state for persistence, excluding runtime credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Session identifier
    pub id: Uuid,
    /// Session configuration
    pub config: SessionConfig,
    /// Buffered outputs not yet acknowledged by consumers
    pub pending_outputs: Vec<BufferedOutput>,
    /// Pending permission request (if any)
    pub pending_permission: Option<PendingPermission>,
    /// Timestamp of last activity
    pub last_activity: DateTime<Utc>,
    /// Whether the Claude process was running when snapshot was taken
    pub was_running: bool,
}

impl SessionSnapshot {
    /// Create a new snapshot
    pub fn new(
        id: Uuid,
        config: SessionConfig,
        pending_outputs: Vec<BufferedOutput>,
        pending_permission: Option<PendingPermission>,
        was_running: bool,
    ) -> Self {
        Self {
            id,
            config,
            pending_outputs,
            pending_permission,
            last_activity: Utc::now(),
            was_running,
        }
    }

    /// Serialize snapshot to JSON bytes
    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec_pretty(self)
    }

    /// Deserialize snapshot from JSON bytes
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_credentials_are_runtime_only_and_redacted() {
        let mut config = sample_config();
        config.portal_credentials = Some(PortalCredentials {
            backend_url: "ws://localhost:3000".into(),
            token: "sensitive-token".into(),
        });
        assert!(!format!("{config:?}").contains("sensitive-token"));
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("sensitive-token"));
        assert!(serde_json::from_str::<SessionConfig>(&json)
            .unwrap()
            .portal_credentials
            .is_none());
        assert_eq!(
            config.portal_environment()[1],
            ("PORTAL_SESSION_TOKEN", "sensitive-token".into())
        );
        config.portal_credentials = None;
        assert!(config
            .portal_environment()
            .iter()
            .all(|(_, value)| value.is_empty()));
    }

    fn sample_config() -> SessionConfig {
        SessionConfig {
            managed_human_checkpoints: false,
            runtime_command: None,
            memory_events_path: None,
            recovery_context: None,
            portal_credentials: None,
            context_updates: Default::default(),
            session_id: Uuid::new_v4(),
            working_directory: PathBuf::from("/tmp/test"),
            session_name: "test-session".to_string(),
            resume: false,
            claude_path: None,
            extra_args: vec![],
            plugin_skill_reminder: None,
            muse_yolo: false,
            agent_type: Default::default(),
            codex_thread_id: None,
            codex_require_resume: false,
            fork_from_session_id: None,
            codex_fork_from_thread_id: None,
            codex_fork_last_turn_id: None,
            claude_conversation_id: None,
            claude_fork_from_conversation_id: None,
        }
    }

    #[test]
    fn test_session_config_serialization() {
        let config = sample_config();
        let json = serde_json::to_string(&config).unwrap();
        let restored: SessionConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(config.session_id, restored.session_id);
        assert_eq!(config.working_directory, restored.working_directory);
        assert_eq!(config.session_name, restored.session_name);
        assert_eq!(config.resume, restored.resume);
        assert_eq!(config.claude_path, restored.claude_path);
        assert!(!restored.muse_yolo);
    }

    #[test]
    fn missing_muse_yolo_defaults_off() {
        let mut value = serde_json::to_value(sample_config()).unwrap();
        value.as_object_mut().unwrap().remove("muse_yolo");
        let restored: SessionConfig = serde_json::from_value(value).unwrap();

        assert!(!restored.muse_yolo);
    }

    #[test]
    fn missing_fork_fields_default_to_none() {
        let mut value = serde_json::to_value(sample_config()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("fork_from_session_id");
        object.remove("codex_fork_from_thread_id");
        object.remove("codex_fork_last_turn_id");
        let restored: SessionConfig = serde_json::from_value(value).unwrap();
        assert!(restored.fork_from_session_id.is_none());
        assert!(restored.codex_fork_from_thread_id.is_none());
        assert!(restored.codex_fork_last_turn_id.is_none());
    }

    #[test]
    fn test_pending_permission_serialization() {
        let perm = PendingPermission {
            suggestions: Vec::new(),
            request_id: "req-123".to_string(),
            tool_name: "Bash".to_string(),
            input: serde_json::json!({"command": "ls -la"}),
            requested_at: Utc::now(),
        };

        let json = serde_json::to_string(&perm).unwrap();
        let restored: PendingPermission = serde_json::from_str(&json).unwrap();

        assert_eq!(perm.request_id, restored.request_id);
        assert_eq!(perm.tool_name, restored.tool_name);
        assert_eq!(perm.input, restored.input);
    }

    #[test]
    fn test_snapshot_roundtrip() {
        let config = sample_config();
        let id = config.session_id;

        let pending_outputs = vec![
            BufferedOutput {
                seq: 0,
                content: serde_json::json!({"type": "output", "text": "hello"}),
                timestamp: Utc::now(),
            },
            BufferedOutput {
                seq: 1,
                content: serde_json::json!({"type": "output", "text": "world"}),
                timestamp: Utc::now(),
            },
        ];

        let pending_permission = Some(PendingPermission {
            suggestions: Vec::new(),
            request_id: "perm-456".to_string(),
            tool_name: "Write".to_string(),
            input: serde_json::json!({"file_path": "/tmp/test.txt"}),
            requested_at: Utc::now(),
        });

        let snapshot = SessionSnapshot::new(id, config, pending_outputs, pending_permission, true);

        // Serialize to bytes
        let bytes = snapshot.to_bytes().unwrap();

        // Deserialize
        let restored = SessionSnapshot::from_bytes(&bytes).unwrap();

        assert_eq!(restored.id, id);
        assert_eq!(restored.pending_outputs.len(), 2);
        assert!(restored.pending_permission.is_some());
        assert!(restored.was_running);
        assert_eq!(restored.pending_permission.unwrap().tool_name, "Write");
    }

    #[test]
    fn test_snapshot_without_pending_permission() {
        let config = sample_config();
        let id = config.session_id;

        let snapshot = SessionSnapshot::new(id, config, vec![], None, false);

        let bytes = snapshot.to_bytes().unwrap();
        let restored = SessionSnapshot::from_bytes(&bytes).unwrap();

        assert_eq!(restored.id, id);
        assert!(restored.pending_outputs.is_empty());
        assert!(restored.pending_permission.is_none());
        assert!(!restored.was_running);
    }
}
