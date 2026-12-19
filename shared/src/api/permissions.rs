//! Permission request payload types.
//!
//! These are Portal-owned: no provider SDK type appears here. The Codex
//! session lib converts codex-codes approval requests into
//! [`CodexPermissionInput`] at its adapter boundary, so the wire format,
//! the `pending_permission_requests.input` rows and the browser decoder stay
//! independent of the codex-codes version each side was built with. Fields
//! the Portal only displays are carried as their wire JSON ([`Value`]) or as
//! plain strings, so a value a newer Codex adds (a new protocol, approval
//! kind or patch type) decodes instead of failing the whole request.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The Codex command-approval `kind` that requires a fresh, one-time human
/// decision (a managed checkpoint).
pub const HUMAN_COMMAND_KIND: &str = "humanCommand";

/// Whether a permission request's `input` is a managed checkpoint that needs
/// a fresh human decision.
///
/// The single rule shared by the backend (which flags the pending row), the
/// session runtime and the browser (which must answer it with a managed
/// response). It reads only `kind`, never decoding the rest of the payload,
/// so it cannot disagree across Portal builds or fail on an unrelated field
/// a newer agent added. An incomplete envelope with that `kind` still counts
/// as managed: a decode failure must never move a checkpoint onto the
/// ordinary approval path.
pub fn requires_fresh_human_decision(input: &Value) -> bool {
    input.get("kind").and_then(Value::as_str) == Some(HUMAN_COMMAND_KIND)
}

/// Typed envelope for a Codex permission request's `input` payload.
///
/// Replaces the prior `serde_json::Value` envelope shared between the proxy
/// (Codex app-server bridge in `codex-session-lib/src/handler.rs`) and the
/// frontend's permission dialog (`frontend/src/pages/dashboard/types.rs`).
/// Both sides used to JSON-poke field names ("itemId", "fileChanges",
/// "serverName", …); this enum makes the contract a compile-time one.
///
/// Closes #725 (proxy-side typed write) and #731 (frontend-side typed read).
///
/// # Wire shape
///
/// Serializes with a `tool` discriminant in camelCase:
///
/// ```json
/// {"tool": "fileChange", "itemId": "call_…", "paths": ["src/main.rs"], "reason": null, "grantRoot": null}
/// {"tool": "applyPatch", "fileChanges": {…}, "grantRoot": null, "reason": null}
/// {"tool": "bash", "command": "ls -la", "cwd": "/tmp"}
/// {"tool": "execCommand", "command": "ls -la", "cwd": "/tmp", "parsedCmd": [...]}
/// {"tool": "permissions", "cwd": "/tmp", "permissions": {…}, "reason": null}
/// {"tool": "mcpElicitation", "serverName": "…"}
/// {"tool": "askUserQuestion", "questions": [...]}
/// ```
///
/// Nested payloads (`fileChanges` values, `parsedCmd`, `permissions`,
/// `questions`) keep the exact JSON Codex sent. A `tool` this build doesn't
/// know decodes as [`CodexPermissionInput::Unknown`].
///
/// The variant is the only authoritative source of the tool kind — the
/// human-readable string ("FileChange", "Bash", etc.) the frontend used to
/// dispatch on is derived from the variant via [`Self::tool_name`] so callers
/// that still want a stringly-typed CSS / sorting key can keep getting one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "camelCase")]
pub enum CodexPermissionInput {
    /// Codex `item/fileChange/requestApproval` — file-modification approval.
    /// The actual diff streamed earlier under the matching `itemId`; the
    /// frontend may enrich the request with `paths` resolved from that item.
    FileChange {
        #[serde(rename = "itemId")]
        item_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(rename = "grantRoot", default, skip_serializing_if = "Option::is_none")]
        grant_root: Option<String>,
    },
    /// Codex `applyPatchApproval` — apply-patch approval (0.130+). Values are
    /// Codex's per-path change objects (`{"type":"add"|"delete"|"update",…}`).
    ApplyPatch {
        #[serde(rename = "fileChanges", default)]
        file_changes: BTreeMap<String, Value>,
        #[serde(rename = "grantRoot", default, skip_serializing_if = "Option::is_none")]
        grant_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Codex `item/commandExecution/requestApproval` — single-string command form.
    Bash {
        /// Codex's approval kind (`command`, `humanCommand`, `writeStdin`, …).
        /// [`HUMAN_COMMAND_KIND`] marks a managed checkpoint that requires a
        /// fresh one-time human decision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(
            rename = "networkApprovalContext",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        network_approval_context: Option<NetworkApprovalContext>,
        #[serde(default)]
        command: String,
        #[serde(default)]
        cwd: String,
        /// Codex's parsed-command entries, as sent.
        #[serde(rename = "parsedCmd", default, skip_serializing_if = "Option::is_none")]
        parsed_cmd: Option<Vec<Value>>,
    },
    /// Codex `execCommandApproval` (0.130+) — argv-vector command form.
    ExecCommand {
        #[serde(default)]
        command: String,
        #[serde(default)]
        cwd: String,
        /// Codex's parsed-command entries, as sent.
        #[serde(rename = "parsedCmd", default, skip_serializing_if = "Option::is_none")]
        parsed_cmd: Option<Vec<Value>>,
    },
    /// Codex `item/permissions/requestApproval` — broader permission profile.
    Permissions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Codex's requested permission profile, as sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permissions: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Codex `mcpServer/elicitation/request` — MCP server prompt.
    /// Wire shape today only carries `serverName`; the upstream typed enum
    /// is richer (Form / Url variants) but the proxy hasn't surfaced those
    /// fields yet — preserved as-is to avoid changing user-visible output.
    McpElicitation {
        #[serde(rename = "serverName", default)]
        server_name: String,
    },
    /// Codex `item/tool/requestUserInput` — reuses the Claude
    /// AskUserQuestion renderer; the Codex question shape is structurally
    /// compatible with Claude's so the frontend keeps a single dispatch.
    AskUserQuestion {
        /// Codex's question objects, as sent.
        #[serde(default)]
        questions: Vec<Value>,
    },
    /// A `tool` this Portal build doesn't know (a newer proxy). Shown with the
    /// generic formatter instead of failing to decode.
    #[serde(other)]
    Unknown,
}

/// Where a Codex command wants network access (`networkApprovalContext`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkApprovalContext {
    #[serde(default)]
    pub host: String,
    /// Codex's protocol name as sent (`http`, `https`, `socks5Tcp`, …).
    pub protocol: String,
}

impl CodexPermissionInput {
    pub fn requires_fresh_human_decision(&self) -> bool {
        matches!(
            self,
            Self::Bash { kind: Some(kind), .. } if kind == HUMAN_COMMAND_KIND
        )
    }

    /// Human-readable tool name matching the historical `tool_name` strings
    /// the wire used to carry alongside this payload. Kept stable for the
    /// frontend's CSS / sort keys and for the existing `PendingPermission`
    /// debug logs.
    pub fn tool_name(&self) -> &'static str {
        match self {
            Self::FileChange { .. } => "FileChange",
            Self::ApplyPatch { .. } => "ApplyPatch",
            Self::Bash { .. } => "Bash",
            Self::ExecCommand { .. } => "ExecCommand",
            Self::Permissions { .. } => "Permissions",
            Self::McpElicitation { .. } => "McpElicitation",
            Self::AskUserQuestion { .. } => "AskUserQuestion",
            Self::Unknown => "Unknown",
        }
    }
}
