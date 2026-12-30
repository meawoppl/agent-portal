//! [`CodexClassifier`]: the [`AgentOutputClassifier`] for the Codex
//! app-server protocol.
//!
//! Maps one `codex_codes::ServerMessage` into neutral [`AgentOutput`]
//! decisions, mirroring the output shaping `handler.rs` currently performs
//! inline in `codex_io_task` — user-visible item/error/notice/passthrough
//! frames become [`AgentOutput::Visible`], approval requests become
//! [`AgentOutput::PermissionRequest`], and pure-lifecycle frames are
//! [`AgentOutput::Noop`].
//!
//! Scope (issue #1165 item 2, "classification boundary"): this implements
//! ONLY [`AgentOutputClassifier`]. Codex's input/permission flow is an async
//! `turn_start`/`respond` RPC owned by `codex_io_task`, which does not fit the
//! sync `AgentAdapter::user_input`/`permission_response` -> `TransportPayload`
//! contract — so `CodexClassifier` deliberately does not implement
//! `AgentAdapter`. Full input-side unification is a separate `AgentRuntime`
//! design (see `docs/design/session-adapter.md`).
//!
//! `TurnCompleted` is intentionally `Noop` here: it carries turn status +
//! token usage and drives per-turn metrics finalization, which is turn/token
//! orchestration that stays in `codex_io_task` (it owns the metrics tracker,
//! subagent-token tracker, and the `latest_token_usage` feed). The classifier
//! is concerned only with user-visible output mapping.
//!
//! Live text snapshots are scoped to the active turn. Completed items still use
//! the durable output path.

use codex_codes::{Notification, ServerMessage, ServerRequest};
use session_lib::{AgentOutput, AgentOutputClassifier};
use shared::live_preview::{
    LivePreview, LivePreviewKey, LivePreviewKind, LIVE_PREVIEW_BYTES, LIVE_PREVIEW_ITEMS,
};
use shared::CodexPermissionInput;

use crate::events::{to_raw_output, ErrorEvent, ItemEvent, PassthroughEvent};
use crate::helpers::format_request_id;

/// Holds bounded cumulative text per item so new subscribers can use the next
/// snapshot even after missing earlier live frames.
#[derive(Debug, Default)]
pub struct CodexClassifier {
    turn: Option<String>,
    previews: std::collections::HashMap<LivePreviewKey, (String, bool)>,
    saturated: bool,
}

impl AgentOutputClassifier for CodexClassifier {
    type Raw = ServerMessage;

    fn classify(&mut self, msg: ServerMessage) -> Vec<AgentOutput> {
        match msg {
            ServerMessage::Notification(notif) => classify_notification(self, notif),
            ServerMessage::Request { id, request } => {
                classify_request(format_request_id(&id), request)
            }
        }
    }
}

impl CodexClassifier {
    fn preview(
        &mut self,
        kind: LivePreviewKind,
        turn: String,
        item: String,
        part: i64,
        delta: &str,
    ) -> Vec<AgentOutput> {
        if self.turn.as_deref() != Some(turn.as_str())
            || turn.is_empty()
            || turn.len() > 512
            || item.is_empty()
            || item.len() > 512
            || delta.is_empty()
        {
            return vec![];
        }
        let key = LivePreviewKey {
            turn,
            item,
            kind,
            part,
        };
        if !self.previews.contains_key(&key) {
            // After skipping a stream, its next fragment is no longer a
            // trusted start. Keep admitting only existing streams this turn.
            self.saturated |= self.previews.len() >= LIVE_PREVIEW_ITEMS;
            if self.saturated {
                return vec![];
            }
        }
        let (text, capped) = self.previews.entry(key.clone()).or_default();
        if *capped {
            return vec![];
        }
        // Never skip an overflowing fragment and append text that follows it.
        if delta.len() > LIVE_PREVIEW_BYTES - text.len() {
            let mut cut = LIVE_PREVIEW_BYTES - text.len();
            while !delta.is_char_boundary(cut) {
                cut -= 1;
            }
            text.push_str(&delta[..cut]);
            let payload = LivePreview {
                key,
                text: text.clone(),
            }
            .into_payload();
            *capped = true;
            return vec![AgentOutput::Ephemeral(payload)];
        }
        text.push_str(delta);
        vec![AgentOutput::Ephemeral(
            LivePreview {
                key,
                text: text.clone(),
            }
            .into_payload(),
        )]
    }

    pub(crate) fn end_turn(&mut self, turn: &str) {
        if self.turn.as_deref() == Some(turn) {
            *self = Self::default();
        }
    }
}

fn classify_notification(
    classifier: &mut CodexClassifier,
    notif: Notification,
) -> Vec<AgentOutput> {
    match notif {
        // Pure lifecycle — no user-facing output (handler returns no event).
        Notification::ThreadStarted(_)
        | Notification::ThreadStatusChanged(_)
        | Notification::ThreadTokenUsageUpdated(_) => vec![AgentOutput::Noop],

        // Turn completion is turn/token orchestration owned by `codex_io_task`
        // (status + usage + metrics finalize). The classifier does not shape it.
        Notification::TurnStarted(p) => {
            if classifier.turn.as_deref() != Some(&p.turn.id) {
                classifier.previews.clear();
                classifier.saturated = false;
                classifier.turn = Some(p.turn.id);
            }
            vec![AgentOutput::Noop]
        }
        Notification::TurnCompleted(_) => vec![AgentOutput::Noop],

        Notification::ItemStarted(p) => {
            let item = serde_json::to_value(&p.item).unwrap_or(serde_json::Value::Null);
            vec![AgentOutput::Visible(to_raw_output(&ItemEvent::started(
                item,
            )))]
        }

        Notification::ItemCompleted(p) => {
            let item = serde_json::to_value(&p.item).unwrap_or(serde_json::Value::Null);
            if let Some(id) = item["id"].as_str() {
                classifier
                    .previews
                    .retain(|key, _| key.turn != p.turn_id || key.item != id);
            }
            let mut final_item = ItemEvent::completed(item);
            final_item.turn_id = Some(p.turn_id);
            vec![AgentOutput::Visible(to_raw_output(&final_item))]
        }

        Notification::Error(p) => {
            vec![AgentOutput::Visible(to_raw_output(&ErrorEvent::new(
                &p.error,
                p.will_retry,
            )))]
        }

        Notification::DeprecationNotice(p) => {
            let summary = if p.summary.is_empty() {
                "(no message)".to_string()
            } else {
                p.summary.clone()
            };
            let event =
                shared::PortalMessage::text(format!("**Codex deprecation notice**: {}", summary))
                    .to_json();
            vec![AgentOutput::Visible(event)]
        }

        // Guardian (Codex's auto-approval reviewer) emits a warning for every
        // action it approves at medium+ risk. Those are routine — only surface
        // warnings that aren't plain approvals (denials, limits, etc.).
        Notification::GuardianWarning(p) if is_guardian_approval(&p.message) => {
            vec![AgentOutput::Noop]
        }

        Notification::GuardianWarning(p) => {
            let message = if p.message.is_empty() {
                "(no message)".to_string()
            } else {
                p.message.clone()
            };
            let event =
                shared::PortalMessage::text(format!("**Codex guardian warning**: {}", message))
                    .to_json();
            vec![AgentOutput::Visible(event)]
        }

        Notification::HookCompleted(notification) => visible_hook_failure(notification)
            .map(|notification| passthrough("hook/completed", &notification))
            .unwrap_or_else(|| vec![AgentOutput::Noop]),

        Notification::AgentMessageDelta(p) => classifier.preview(
            LivePreviewKind::CodexReply,
            p.turn_id,
            p.item_id,
            0,
            &p.delta,
        ),
        Notification::PlanDelta(p) => classifier.preview(
            LivePreviewKind::CodexPlan,
            p.turn_id,
            p.item_id,
            0,
            &p.delta,
        ),
        Notification::ReasoningDelta(p) => classifier.preview(
            LivePreviewKind::CodexReasoningSummary,
            p.turn_id,
            p.item_id,
            p.summary_index,
            &p.delta,
        ),
        Notification::CmdOutputDelta(p) => classifier.preview(
            LivePreviewKind::CodexCommandOutput,
            p.turn_id,
            p.item_id,
            0,
            &p.delta,
        ),
        Notification::FileChangeOutputDelta(p) => classifier.preview(
            LivePreviewKind::CodexFileOutput,
            p.turn_id,
            p.item_id,
            0,
            &p.delta,
        ),
        Notification::TurnPlanUpdated(p) => passthrough("turn/plan/updated", &p),
        Notification::TurnDiffUpdated(p) => passthrough("turn/diff/updated", &p),
        Notification::FileChangePatchUpdated(p) => passthrough("item/fileChange/patchUpdated", &p),
        Notification::ContextCompacted(p) => passthrough("thread/compacted", &p),

        // Everything else (status notifications, deltas, realtime, hooks,
        // unknown) is not user-facing — the handler logs at debug and emits
        // nothing.
        _ => vec![AgentOutput::Noop],
    }
}

/// Preserve actionable hook failures without turning per-model-call hooks
/// into a transcript stream. Model-only context and opaque source metadata are
/// deliberately excluded from this user-facing bounded projection.
fn visible_hook_failure(
    mut notification: codex_codes::HookCompletedNotification,
) -> Option<codex_codes::HookCompletedNotification> {
    use codex_codes::{HookEventName, HookOutputEntryKind, HookRunStatus};
    if matches!(
        notification.run.event_name,
        HookEventName::PreModelRequest | HookEventName::PostModelRequest
    ) || !matches!(
        notification.run.status,
        HookRunStatus::Failed | HookRunStatus::Blocked
    ) {
        return None;
    }
    let run = &mut notification.run;
    run.source = None;
    run.entries
        .retain(|entry| !matches!(entry.kind, HookOutputEntryKind::Context));
    run.entries.truncate(8);
    for entry in &mut run.entries {
        entry.text = shared::strings::truncate_with_ellipsis(&entry.text, 2_000);
    }
    run.status_message = run
        .status_message
        .as_ref()
        .map(|message| shared::strings::truncate_with_ellipsis(message, 2_000));
    run.source_path.0 = shared::strings::truncate_with_ellipsis(&run.source_path.0, 1_000);
    Some(notification)
}

fn is_guardian_approval(message: &str) -> bool {
    message.starts_with("Automatic approval review approved")
}

fn classify_request(request_id: String, request: ServerRequest) -> Vec<AgentOutput> {
    match request {
        ServerRequest::CmdExecApproval(p) => permission(
            request_id,
            CodexPermissionInput::Bash {
                kind: p.kind.as_ref().map(wire_str),
                reason: p.reason,
                network_approval_context: p.network_approval_context.as_ref().map(|context| {
                    shared::NetworkApprovalContext {
                        host: context.host.clone(),
                        protocol: wire_str(&context.protocol),
                    }
                }),
                command: p.command.unwrap_or_else(|| "(unknown)".to_string()),
                cwd: p.cwd.map(|c| c.0).unwrap_or_default(),
                parsed_cmd: None,
            },
        ),

        ServerRequest::FileChangeApproval(p) => permission(
            request_id,
            CodexPermissionInput::FileChange {
                item_id: p.item_id,
                paths: vec![],
                reason: p.reason,
                grant_root: p.grant_root,
            },
        ),

        ServerRequest::ExecCommandApproval(p) => {
            let command = if p.command.is_empty() {
                "(unknown)".to_string()
            } else {
                p.command.join(" ")
            };
            let parsed_cmd =
                (!p.parsed_cmd.is_empty()).then(|| p.parsed_cmd.iter().map(wire).collect());
            permission(
                request_id,
                CodexPermissionInput::ExecCommand {
                    command,
                    cwd: p.cwd,
                    parsed_cmd,
                },
            )
        }

        ServerRequest::ApplyPatchApproval(p) => permission(
            request_id,
            CodexPermissionInput::ApplyPatch {
                file_changes: p
                    .file_changes
                    .iter()
                    .map(|(path, change)| (path.clone(), wire(change)))
                    .collect(),
                grant_root: p.grant_root,
                reason: p.reason,
            },
        ),

        ServerRequest::PermissionsRequestApproval(p) => permission(
            request_id,
            CodexPermissionInput::Permissions {
                cwd: Some(p.cwd.0),
                permissions: Some(wire(&p.permissions)),
                reason: p.reason,
            },
        ),

        ServerRequest::ToolRequestUserInput(p) => permission(
            request_id,
            CodexPermissionInput::AskUserQuestion {
                questions: p.questions.iter().map(wire).collect(),
            },
        ),

        ServerRequest::McpServerElicitationRequest(_p) => permission(
            request_id,
            // Preserve the existing "(unknown)" default — the typed params
            // expose no server identifier (matches handler.rs).
            CodexPermissionInput::McpElicitation {
                server_name: "(unknown)".to_string(),
            },
        ),

        // Internal / system requests — surface a portal message so the user
        // sees what was requested; we can't meaningfully auto-respond.
        ServerRequest::ItemToolCall(p) => {
            let tool = if p.tool.is_empty() {
                "(unknown)"
            } else {
                &p.tool
            };
            let event =
                shared::PortalMessage::text(format!("**Codex tool call**: `{}`", tool)).to_json();
            vec![AgentOutput::Visible(event)]
        }
        // Already answered with an error by the I/O task (Portal never
        // supplies ChatGPT tokens); say what to do. The request's account id
        // stays out of the transcript.
        ServerRequest::ChatgptAuthTokensRefresh(_p) => {
            let event = shared::PortalMessage::text(
                "**Codex's ChatGPT sign-in needs renewing**, which Agent Portal cannot do. \
                 Sign in to Codex on this session's computer with `codex login`, then restart \
                 the session."
                    .to_string(),
            )
            .to_json();
            vec![AgentOutput::Visible(event)]
        }
        ServerRequest::AttestationGenerate(_p) => {
            let event = shared::PortalMessage::text(
                "**Codex requested attestation generation** (not handled).".to_string(),
            )
            .to_json();
            vec![AgentOutput::Visible(event)]
        }

        ServerRequest::Unknown { method, .. } => {
            tracing::warn!("Unknown Codex request: {}", method);
            vec![AgentOutput::Noop]
        }
    }
}

/// The wire JSON of a codex-codes value, for the Portal permission payload
/// (which carries Codex's display-only sub-objects as JSON rather than SDK
/// types). These derived types always serialize.
fn wire<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

/// The wire spelling of a codex-codes string enum (e.g. `humanCommand`).
fn wire_str<T: serde::Serialize>(value: &T) -> String {
    match wire(value) {
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    }
}

/// Build a neutral `PermissionRequest` from a typed Codex permission input,
/// matching what `Session`'s neutral `PermissionRequest` handling expects:
/// `tool_name` from the typed variant, `input` re-serialized to JSON, no
/// suggestions (codex carries none).
fn permission(request_id: String, input: CodexPermissionInput) -> Vec<AgentOutput> {
    let tool_name = input.tool_name().to_string();
    let input_value = serde_json::to_value(&input).unwrap_or(serde_json::Value::Null);
    vec![AgentOutput::PermissionRequest {
        request_id,
        tool_name,
        input: input_value,
        suggestions: vec![],
    }]
}

/// `{"type": method, "params": <serialized p>}` passthrough for streaming/delta
/// notifications without a purpose-built renderer.
fn passthrough<P: serde::Serialize>(method: &str, p: &P) -> Vec<AgentOutput> {
    let params = serde_json::to_value(p).unwrap_or(serde_json::Value::Null);
    vec![AgentOutput::Visible(to_raw_output(&PassthroughEvent::new(
        method, params,
    )))]
}

#[cfg(test)]
mod tests {
    //! Ported from `handler.rs`'s suite, asserting the same JSON shapes — but
    //! against `AgentOutput` instead of `IoEvent`. Construct typed param structs
    //! from JSON via `serde_json::from_value`, then classify the typed
    //! `ServerMessage` directly (the form the I/O task hands to `classify`).
    use super::*;
    use codex_codes::{Notification, RequestId, ServerMessage, ServerRequest};
    use serde_json::json;

    fn classify(msg: ServerMessage) -> Vec<AgentOutput> {
        CodexClassifier::default().classify(msg)
    }

    #[test]
    fn five_live_surfaces_accumulate_by_item_and_summary_part() {
        let mut classifier = CodexClassifier::default();
        classifier.classify(
            ServerMessage::from_value(json!({
                "method": "turn/started", "params": {"threadId": "thread",
                "turn": {"id": "turn", "items": [], "status": "inProgress"}}
            }))
            .unwrap(),
        );
        use LivePreviewKind::*;
        for (method, kind) in [
            ("item/agentMessage/delta", CodexReply),
            ("item/plan/delta", CodexPlan),
            ("item/reasoning/summaryTextDelta", CodexReasoningSummary),
            ("item/commandExecution/outputDelta", CodexCommandOutput),
            ("item/fileChange/outputDelta", CodexFileOutput),
        ] {
            for (part, delta, expected) in [
                (0, "hel", "hel"),
                (0, "lo", "hello"),
                (
                    1,
                    "!",
                    if kind == CodexReasoningSummary {
                        "!"
                    } else {
                        "hello!"
                    },
                ),
            ] {
                let raw = serde_json::json!({"method": method, "params": {
                    "threadId": "thread", "turnId": "turn", "itemId": "item",
                    "summaryIndex": part, "delta": delta,
                }});
                let output = classifier.classify(ServerMessage::from_value(raw).unwrap());
                let [AgentOutput::Ephemeral(payload)] = output.as_slice() else {
                    panic!("expected live snapshot for {method}: {output:?}");
                };
                let preview = LivePreview::from_payload(payload).unwrap();
                assert_eq!(preview.key.kind, kind);
                assert_eq!(preview.text, expected);
            }
        }
    }

    #[test]
    fn model_list_change_is_session_neutral() {
        // The picker uses CodexModel::known(), so there is no model/list cache to refresh.
        let msg = ServerMessage::from_value(json!({
            "method": "model/list/changed",
            "params": { "modelProvider": "openai" }
        }))
        .unwrap();
        assert!(matches!(
            &msg,
            ServerMessage::Notification(Notification::ModelListChanged(event))
                if event.model_provider == "openai"
        ));
        assert_eq!(classify(msg), vec![AgentOutput::Noop]);
    }

    #[test]
    fn item_started_is_visible_item_event() {
        let notif: codex_codes::ItemStartedNotification = serde_json::from_value(json!({
            "item": { "type": "userMessage", "id": "i1", "content": [] },
            "startedAtMs": 0,
            "threadId": "t",
            "turnId": "tu"
        }))
        .unwrap();
        let out = classify(ServerMessage::Notification(Notification::ItemStarted(
            notif,
        )));
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::Visible(v) => {
                assert_eq!(v["type"], "item.started");
                assert!(v.get("item").is_some());
            }
            other => panic!("expected Visible, got {other:?}"),
        }
    }

    #[test]
    fn error_notification_uses_typed_message() {
        let notif: codex_codes::ErrorNotification = serde_json::from_value(json!({
            "error": { "message": "model unavailable" },
            "threadId": "t",
            "turnId": "tu",
            "willRetry": false
        }))
        .unwrap();
        let out = classify(ServerMessage::Notification(Notification::Error(notif)));
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::Visible(v) => {
                assert_eq!(v["type"], "error");
                assert_eq!(v["message"], "model unavailable");
            }
            other => panic!("expected Visible, got {other:?}"),
        }
    }

    #[test]
    fn retry_notification_retains_typed_capacity_and_retry_metadata() {
        let notif: codex_codes::ErrorNotification = serde_json::from_str(
            r#"{"error":{"message":"capacity unavailable","codexErrorInfo":"policyCapacityUnavailable"},"willRetry":true}"#,
        ).unwrap();
        let out = classify(ServerMessage::Notification(Notification::Error(notif)));
        let AgentOutput::Visible(value) = &out[0] else {
            panic!("expected visible error")
        };
        assert_eq!(value["willRetry"], true);
        assert_eq!(value["codexErrorInfo"], "policyCapacityUnavailable");
    }

    #[test]
    fn context_compacted_is_passthrough() {
        let notif: codex_codes::ContextCompactedNotification = serde_json::from_value(json!({
            "threadId": "thread-1",
            "turnId": "turn-1"
        }))
        .unwrap();
        let out = classify(ServerMessage::Notification(Notification::ContextCompacted(
            notif,
        )));
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::Visible(v) => {
                assert_eq!(v["type"], "thread/compacted");
                assert_eq!(v["params"]["threadId"], "thread-1");
                assert_eq!(v["params"]["turnId"], "turn-1");
            }
            other => panic!("expected Visible, got {other:?}"),
        }
    }

    fn guardian_warning(message: &str) -> ServerMessage {
        let notif: codex_codes::GuardianWarningNotification =
            serde_json::from_value(json!({ "message": message, "threadId": "t" })).unwrap();
        ServerMessage::Notification(Notification::GuardianWarning(notif))
    }

    #[test]
    fn guardian_approval_warning_is_noop() {
        let out = classify(guardian_warning(
            "Automatic approval review approved (risk: medium, authorization: high): reads a file.",
        ));
        assert_eq!(out, vec![AgentOutput::Noop]);
    }

    #[test]
    fn guardian_non_approval_warning_is_visible() {
        let out = classify(guardian_warning(
            "Automatic approval review denied (risk: high): deletes the repo.",
        ));
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], AgentOutput::Visible(_)));
    }

    #[test]
    fn turn_completed_is_noop_owned_by_io_task() {
        let notif: codex_codes::TurnCompletedNotification = serde_json::from_value(json!({
            "threadId": "t",
            "turn": { "id": "tu1", "items": [], "status": "completed" }
        }))
        .unwrap();
        let out = classify(ServerMessage::Notification(Notification::TurnCompleted(
            notif,
        )));
        assert_eq!(out, vec![AgentOutput::Noop]);
    }

    #[test]
    fn file_change_approval_is_permission_request() {
        let req: codex_codes::FileChangeRequestApprovalParams = serde_json::from_value(json!({
            "itemId": "item-1",
            "reason": "writes /etc/passwd",
            "threadId": "t1",
            "turnId": "tu1",
            "startedAtMs": 0
        }))
        .unwrap();
        let out = classify(ServerMessage::Request {
            id: RequestId::Integer(7),
            request: ServerRequest::FileChangeApproval(req),
        });
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::PermissionRequest {
                request_id,
                tool_name,
                input,
                suggestions,
            } => {
                assert_eq!(request_id, "7");
                assert_eq!(tool_name, "FileChange");
                assert_eq!(input["tool"], "fileChange");
                assert_eq!(input["itemId"], "item-1");
                assert_eq!(input["reason"], "writes /etc/passwd");
                assert!(suggestions.is_empty());
            }
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    }

    #[test]
    fn exec_command_approval_joins_argv() {
        let req: codex_codes::ExecCommandApprovalParams = serde_json::from_value(json!({
            "callId": "call-1",
            "conversationId": "conv-1",
            "command": ["ls", "-la", "/tmp"],
            "cwd": "/home/user",
            "parsedCmd": []
        }))
        .unwrap();
        let out = classify(ServerMessage::Request {
            id: RequestId::String("abc".to_string()),
            request: ServerRequest::ExecCommandApproval(req),
        });
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::PermissionRequest {
                request_id,
                tool_name,
                input,
                ..
            } => {
                assert_eq!(request_id, "abc");
                assert_eq!(tool_name, "ExecCommand");
                assert_eq!(input["command"], "ls -la /tmp");
                assert_eq!(input["cwd"], "/home/user");
            }
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    }

    #[test]
    fn sandbox_retry_requests_fresh_approval_for_the_same_item() {
        // Codex reuses itemId on a sandbox retry. Each decision must route
        // back to its own JSON-RPC request, including the initial approval.
        for (id, approval) in [(1, None), (2, Some("retry"))] {
            let mut params = json!({
                "itemId": "same-item", "command": "echo hello", "cwd": "/work",
                "startedAtMs": 0, "threadId": "t", "turnId": "tu"
            });
            if let Some(approval) = approval {
                params["approvalId"] = json!(approval);
            }
            let out = classify(ServerMessage::Request {
                id: RequestId::Integer(id),
                request: ServerRequest::CmdExecApproval(serde_json::from_value(params).unwrap()),
            });
            assert!(matches!(out.as_slice(),
                [AgentOutput::PermissionRequest { request_id, .. }] if request_id == &id.to_string()
            ));
        }
    }

    #[test]
    fn cmd_exec_approval_unwraps_options() {
        let req: codex_codes::CommandExecutionRequestApprovalParams =
            serde_json::from_value(json!({
                "itemId": "item-2",
                "command": "echo hello",
                "cwd": "/work",
                "startedAtMs": 0,
                "threadId": "t",
                "turnId": "tu"
            }))
            .unwrap();
        let out = classify(ServerMessage::Request {
            id: RequestId::Integer(1),
            request: ServerRequest::CmdExecApproval(req),
        });
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::PermissionRequest {
                tool_name, input, ..
            } => {
                assert_eq!(tool_name, "Bash");
                assert_eq!(input["command"], "echo hello");
                assert_eq!(input["cwd"], "/work");
            }
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    }

    #[test]
    fn apply_patch_approval_preserves_file_changes_map() {
        let req: codex_codes::ApplyPatchApprovalParams = serde_json::from_value(json!({
            "callId": "c",
            "conversationId": "cv",
            "fileChanges": {
                "/tmp/a.rs": { "type": "add", "content": "fn a() {}" },
                "/tmp/b.rs": { "type": "delete", "content": "old contents" }
            },
            "reason": "tidy up"
        }))
        .unwrap();
        let out = classify(ServerMessage::Request {
            id: RequestId::Integer(2),
            request: ServerRequest::ApplyPatchApproval(req),
        });
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::PermissionRequest {
                tool_name, input, ..
            } => {
                assert_eq!(tool_name, "ApplyPatch");
                let keys: Vec<&str> = input["fileChanges"]
                    .as_object()
                    .map(|m| m.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                assert!(keys.contains(&"/tmp/a.rs"));
                assert!(keys.contains(&"/tmp/b.rs"));
                assert_eq!(input["reason"], "tidy up");
            }
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    }

    #[test]
    fn mcp_elicitation_preserves_unknown_default() {
        let req: codex_codes::McpServerElicitationRequestParams = serde_json::from_value(json!({
            "mode": "url",
            "elicitationId": "e1",
            "message": "please auth",
            "url": "https://example.com/auth"
        }))
        .unwrap();
        let out = classify(ServerMessage::Request {
            id: RequestId::Integer(3),
            request: ServerRequest::McpServerElicitationRequest(req),
        });
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::PermissionRequest {
                tool_name, input, ..
            } => {
                assert_eq!(tool_name, "McpElicitation");
                assert_eq!(input["serverName"], "(unknown)");
            }
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    }
    fn hook_notification(event: &str, status: &str) -> codex_codes::HookCompletedNotification {
        serde_json::from_value(json!({
            "threadId": "thread", "turnId": "turn", "run": {
                "id": "hook", "eventName": event, "status": status,
                "scope": "turn", "executionMode": "sync", "handlerType": "command", "sourcePath": "/hooks/check",
                "statusMessage": "Hook refused the operation",
                "source": { "opaque": "model-only source" },
                "entries": [{"kind":"context","text":"model-only context"},{"kind":"error","text":"Human-readable refusal"}]
            }
        })).unwrap()
    }

    #[test]
    fn hook_failures_are_visible_without_model_only_context_or_lifecycle_noise() {
        for status in ["failed", "blocked"] {
            let output = classify(ServerMessage::Notification(Notification::HookCompleted(
                hook_notification("preToolUse", status),
            )));
            let [AgentOutput::Visible(event)] = output.as_slice() else {
                panic!("hook failure must be visible")
            };
            assert_eq!(event["type"], "hook/completed");
            assert_eq!(
                event["params"]["run"]["entries"][0]["text"],
                "Human-readable refusal"
            );
            assert!(!event.to_string().contains("model-only"));
        }
        for event in ["preModelRequest", "postModelRequest"] {
            for status in ["failed", "blocked", "completed"] {
                assert_eq!(
                    classify(ServerMessage::Notification(Notification::HookCompleted(
                        hook_notification(event, status)
                    ))),
                    vec![AgentOutput::Noop]
                );
            }
        }
        for status in ["running", "completed", "stopped"] {
            assert_eq!(
                classify(ServerMessage::Notification(Notification::HookCompleted(
                    hook_notification("preToolUse", status)
                ))),
                vec![AgentOutput::Noop]
            );
        }
    }

    #[test]
    fn hook_failure_diagnostic_projection_is_bounded() {
        let mut notification = hook_notification("userPromptSubmit", "blocked");
        notification.run.entries = (0..100)
            .map(|_| codex_codes::HookOutputEntry {
                kind: codex_codes::HookOutputEntryKind::Error,
                text: "x".repeat(10_000),
            })
            .collect();
        notification.run.status_message = Some("x".repeat(10_000));
        notification.run.source_path.0 = "x".repeat(10_000);
        let bounded = visible_hook_failure(notification).unwrap();
        assert_eq!(bounded.run.entries.len(), 8);
        assert!(bounded
            .run
            .entries
            .iter()
            .all(|entry| entry.text.chars().count() <= 2_000));
        assert!(bounded.run.status_message.unwrap().chars().count() <= 2_000);
        assert!(bounded.run.source_path.0.chars().count() <= 1_000);
        assert!(bounded.run.source.is_none());
    }

    #[test]
    fn human_command_preparation_preserves_context_without_remembered_suggestions() {
        let params = serde_json::from_value(json!({
            "command": "deploy", "cwd": "/workspace", "kind": "humanCommand",
            "reason": "Managed policy checkpoint", "networkApprovalContext": {"host":"example.com","protocol":"https"}
        })).unwrap();
        let output = classify(ServerMessage::Request {
            id: RequestId::Integer(42),
            request: ServerRequest::CmdExecApproval(params),
        });
        let [AgentOutput::PermissionRequest {
            input, suggestions, ..
        }] = output.as_slice()
        else {
            panic!("expected manual permission")
        };
        let typed: CodexPermissionInput = serde_json::from_value(input.clone()).unwrap();
        assert!(typed.requires_fresh_human_decision());
        assert!(suggestions.is_empty());
        assert_eq!(input["reason"], "Managed policy checkpoint");
        assert_eq!(input["networkApprovalContext"]["host"], "example.com");
    }
}
