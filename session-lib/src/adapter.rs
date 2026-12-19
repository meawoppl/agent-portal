//! Agent-neutral protocol boundary (refactor #1165 item 2).
//!
//! The generic `Session<A>` core never touches `claude_codes` / `codex_codes`
//! protocol types. The one trait here, [`AgentOutputClassifier`], parses a unit
//! of agent output into neutral [`AgentOutput`] decisions. It runs **inside each
//! per-agent I/O task** (Claude's `claude_io_task` via [`ClaudeAdapter`]; Codex's
//! via `CodexClassifier`), which then emits `IoEvent::Classified(AgentOutput)`;
//! `Session` only maps those neutral decisions to `SessionEvent`s.
//!
//! The **input** side (turning neutral [`crate::io::IoCommand`]s into the
//! agent's wire form) is NOT a trait — there is no agent-neutral input
//! abstraction. Each I/O task serializes input directly against its typed
//! client (Claude: `ClaudeInput` / `ControlResponse` to stdin; Codex:
//! `turn_start` / `respond` RPC). Phase-A slice 2 removed the old
//! Claude-transport-shaped `AgentAdapter` input trait, which couldn't fit
//! Codex's async RPC model. A future `AgentRuntime` may unify it.
//!
//! See `docs/design/session-adapter.md` and `docs/design/agent-runtime.md`.

use shared::SubagentRetryStatus;

/// One unit of agent stdout, as opaque wire JSON. The classifier parses it.
pub type RawUnit = serde_json::Value;

/// A neutral decision produced by the classifier from one unit of agent output.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentOutput {
    /// User-visible output to forward/persist verbatim (opaque wire JSON).
    Visible(serde_json::Value),
    /// A permission/control request awaiting a response.
    PermissionRequest {
        /// Neutral correlation id, echoed back in [`crate::io::IoCommand::Permission`].
        request_id: String,
        /// Stringly-typed tool name (the same key the claude path carries
        /// verbatim from `ToolUseRequest`).
        tool_name: String,
        /// Tool input parameters.
        input: serde_json::Value,
        /// Suggested permissions, exactly as the agent sent them (Claude's
        /// `permission_suggestions` objects).
        suggestions: Vec<serde_json::Value>,
    },
    /// Withdraw a control request without replying to the agent.
    PermissionCancelled { request_id: String },
    /// Fatal "conversation not found" → maps to `SessionEvent::SessionNotFound`.
    NotFound,
    /// An ephemeral tool-progress heartbeat (Claude's `tool_progress` frame).
    ///
    /// A distinct outcome from `Visible` on purpose: heartbeats are pure
    /// live-status and must NOT be buffered or persisted (a long-running tool
    /// emits one every ~30s — a 20-minute Bash call would otherwise write ~40
    /// junk rows into `messages` and render ~40 "Unrecognized Message" cards).
    /// `Session` maps this to `SessionEvent::ToolProgress` without touching the
    /// replay buffer; the proxy forwards it on a typed side-channel that the
    /// backend fans out to web clients (never to the DB). Codex has no analogue
    /// today, so only `ClaudeAdapter` produces it.
    ToolProgress {
        /// The heartbeat's own id (`<tool_use_id>-heartbeat-N`).
        tool_use_id: String,
        /// The running tool's id when Claude provides it (see the wire docs on
        /// `shared::ProxyToServer::ToolProgress`).
        parent_tool_use_id: Option<String>,
        tool_name: String,
        elapsed_time_seconds: f64,
        /// The `Task` sub-agent this progress belongs to, when Claude reports
        /// one (#1474) — e.g. which agent a long-running `Task` is running.
        subagent_type: Option<String>,
        /// Sub-agent retry state, present only while an attempt is being
        /// retried after an error (#1474).
        subagent_retry: Option<SubagentRetryStatus>,
    },
    /// Live-status output that must stream to the UI but must **never** be
    /// buffered or persisted.
    ///
    /// The general case of [`AgentOutput::ToolProgress`], which is the
    /// Claude-shaped specialization (`tool_use_id` / `elapsed_time_seconds`).
    /// Muse's journal marks roughly a third of its records `ephemeral` —
    /// streamed output deltas and task-status chatter — whose final content
    /// arrives separately on a durable record, so persisting them would
    /// duplicate the answer in the transcript. Payload is opaque wire JSON
    /// carrying its own `payload_type`, same neutrality as
    /// [`AgentOutput::Visible`].
    ///
    /// `Session` maps this to `SessionEvent::Ephemeral` **without touching
    /// the replay buffer**.
    Ephemeral(serde_json::Value),
    /// Internal ack / nothing for the consumer — `Session` skips it.
    Noop,
}

/// Neutral permission decision — the agent-agnostic form of
/// [`crate::io::PermissionResponse`], minus the concrete `claude_codes` types.
#[derive(Debug, Clone, Default)]
pub struct PermissionDecision {
    pub human_decision: Option<shared::HumanDecision>,
    /// Whether to allow the tool use.
    pub allow: bool,
    /// Optional modified input (for edit suggestions).
    pub modified_input: Option<serde_json::Value>,
    /// Permission updates to remember ("always allow"): the agent's own
    /// suggestion objects, verbatim.
    pub remember: Vec<serde_json::Value>,
    /// Reason for denial (used when `allow` is false).
    pub reason: Option<String>,
}

/// Output-classification boundary: parse one unit of agent output into neutral
/// [`AgentOutput`] decisions — the part of the protocol surface every backend
/// can honestly implement (both Claude and Codex map their output here).
///
/// Generic over the input unit via [`Raw`](AgentOutputClassifier::Raw) because
/// the backends' output units differ: Claude's I/O task yields opaque stdout
/// JSON (`serde_json::Value`), while Codex's yields a typed
/// `codex_codes::ServerMessage` that is **not** `Deserialize` (the SDK parses
/// it with custom logic), so it cannot be reconstructed from a `Value`. Pinning
/// a single `Raw = Value` would lock Codex out; the associated type lets each
/// backend classify its native unit while sharing the neutral [`AgentOutput`].
///
/// The input side (turning neutral commands into wire form) is deliberately
/// NOT part of this trait: it lives in each I/O task against its typed client,
/// because the agents' input models diverge (Claude writes to stdin
/// synchronously; Codex issues async `turn_start`/`respond` RPCs). See the
/// module docs.
///
/// `Send + Sync + 'static` so a boxed classifier can be held across threads if
/// needed and `Session<A>` stays `Sync` for consumers that share a session (the
/// launcher holds sessions in shared state). Classifiers are stateless today;
/// any future stateful classifier must use interior mutability that is itself
/// `Sync`.
pub trait AgentOutputClassifier: Send + Sync + 'static {
    /// The native output unit this classifier parses (Claude: `serde_json::Value`
    /// stdout JSON; Codex: `codex_codes::ServerMessage`).
    type Raw;

    /// Parse + classify one unit of agent output into 0..n neutral decisions.
    ///
    /// `&mut self` so future stateful classifiers (e.g. codex, which threads a
    /// request-id ↔ tool map) can update internal state. Claude is stateless
    /// and 1:1 (one unit → exactly one `AgentOutput`).
    fn classify(&mut self, raw: Self::Raw) -> Vec<AgentOutput>;
}

/// Claude-protocol output classifier. Stateless; a unit struct.
///
/// The input side (building `ClaudeInput` / `ControlResponse` from neutral
/// commands) lives in `claude_io_task`, which owns the typed client — there is
/// no agent-neutral input trait (phase A slice 2 removed the old
/// `AgentAdapter`; see `docs/design/agent-runtime.md`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeAdapter;

impl AgentOutputClassifier for ClaudeAdapter {
    type Raw = RawUnit;

    fn classify(&mut self, raw: RawUnit) -> Vec<AgentOutput> {
        use claude_codes::io::{
            ContentDelta, ControlRequestPayload, StatusMessageStatus, StreamEvent,
        };
        use claude_codes::ClaudeOutput;

        // Parse failure → forward verbatim, never panic. Mirrors the proxy/io
        // path which keeps unparseable JSON visible rather than dropping it.
        let output: ClaudeOutput = match serde_json::from_value(raw.clone()) {
            Ok(output) => output,
            Err(_) => return vec![AgentOutput::Visible(raw)],
        };

        match output {
            // "No conversation found" → session not found locally. Any other
            // Result is ordinary user-visible output.
            ClaudeOutput::Result(ref res) => {
                if res.is_error
                    && res
                        .errors
                        .iter()
                        .any(|e| e.contains("No conversation found"))
                {
                    vec![AgentOutput::NotFound]
                } else {
                    vec![AgentOutput::Visible(raw)]
                }
            }
            // Tool permission request → neutral PermissionRequest. Any other
            // ControlRequest variant (hooks, mcp, initialize) is forwarded
            // verbatim, matching `next_event`'s fall-through.
            ClaudeOutput::ControlRequest(ref req) => {
                if let ControlRequestPayload::CanUseTool(ref tool_req) = req.request {
                    // Claude has already ended the turn and will not wait for a reply.
                    if tool_req.non_blocking == Some(true) {
                        return vec![AgentOutput::Noop];
                    }
                    // Taken from the raw frame, not the typed request, so
                    // every key and update type Claude sent survives.
                    let suggestions =
                        shared::PermissionSuggestion::from_claude_control_request(&raw)
                            .into_iter()
                            .map(serde_json::Value::from)
                            .collect();
                    vec![AgentOutput::PermissionRequest {
                        request_id: req.request_id.clone(),
                        tool_name: tool_req.tool_name.clone(),
                        input: tool_req.input.clone(),
                        suggestions,
                    }]
                } else {
                    vec![AgentOutput::Visible(raw)]
                }
            }
            // Cancellation is control state, never transcript content. The CLI
            // ignores subsequent responses and expects no reply to this frame.
            ClaudeOutput::ControlCancelRequest(cancel) => vec![AgentOutput::PermissionCancelled {
                request_id: cancel.request_id,
            }],
            // Control responses are CLI acks — internal, the consumer skips.
            ClaudeOutput::ControlResponse(_) => vec![AgentOutput::Noop],
            // Tool-progress heartbeat → ephemeral live status, never persisted.
            // Handled explicitly (not via the `Visible` fall-through) so a
            // long-running tool's ~30s heartbeats don't flood `messages` /
            // render as "Unrecognized Message" cards. See `AgentOutput::ToolProgress`.
            ClaudeOutput::ToolProgress(tp) => vec![AgentOutput::ToolProgress {
                tool_use_id: tp.tool_use_id,
                parent_tool_use_id: tp.parent_tool_use_id,
                tool_name: tp.tool_name,
                elapsed_time_seconds: tp.elapsed_time_seconds,
                subagent_type: tp.subagent_type,
                // Map the SDK's retry struct onto the portal's wire shape,
                // keeping only what the live pill renders (#1474). `heartbeat`
                // is deliberately not carried: every frame on this channel is
                // already a keepalive tick as far as the strip is concerned, so
                // the flag has no user-facing meaning today.
                subagent_retry: tp.subagent_retry.map(|r| SubagentRetryStatus {
                    attempt: r.attempt,
                    max_retries: r.max_retries,
                    error_category: r.error_category,
                }),
            }],
            // Prompt suggestions are composer state, not transcript content.
            // Route them over the non-persisted side-channel so they neither
            // consume retention rows nor render as unknown-message cards.
            ClaudeOutput::PromptSuggestion(_) => vec![AgentOutput::Ephemeral(raw)],
            ClaudeOutput::System(ref system) if system.as_permission_check_status().is_some() => {
                vec![AgentOutput::Ephemeral(raw)]
            }
            // `--include-partial-messages` adds a `requesting` status before
            // every API request; it is stale once the reply streams, so keep
            // it out of the transcript. Compaction statuses stay visible.
            ClaudeOutput::System(ref system)
                if system.as_status().and_then(|s| s.status)
                    == Some(StatusMessageStatus::Requesting) =>
            {
                vec![AgentOutput::Noop]
            }
            // Partial-message deltas feed the live view only; the complete
            // `assistant` frames remain the transcript record. Keep-alives
            // and thinking signatures have nothing to show.
            ClaudeOutput::StreamEvent(ref frame) => match &frame.event {
                StreamEvent::Ping => vec![AgentOutput::Noop],
                StreamEvent::ContentBlockDelta(d)
                    if matches!(d.delta, ContentDelta::Signature(_)) =>
                {
                    vec![AgentOutput::Noop]
                }
                _ => vec![AgentOutput::Ephemeral(raw)],
            },
            // Everything else (System, User, Assistant, Error, RateLimitEvent)
            // is user-visible.
            _ => vec![AgentOutput::Visible(raw)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // --- classify golden tests ---------------------------------------------

    #[test]
    fn permission_check_status_is_live_only_but_unknown_system_frames_remain_visible() {
        for status in ["checking", "done"] {
            let raw = json!({"type":"system","subtype":"permission_check_status","status":status,"tool_use_id":"tool","uuid":"frame","session_id":"session"});
            let output = serde_json::from_value(raw.clone()).unwrap();
            assert!(matches!(
                ClaudeAdapter.classify(output).as_slice(),
                [AgentOutput::Ephemeral(_)]
            ));
        }
        let raw = json!({"type":"system","subtype":"new_safety_notice","session_id":"session"});
        let output = serde_json::from_value(raw).unwrap();
        assert!(matches!(
            ClaudeAdapter.classify(output).as_slice(),
            [AgentOutput::Visible(_)]
        ));
    }

    #[test]
    fn classify_control_cancel_is_not_visible_output() {
        let mut adapter = ClaudeAdapter;
        for raw in [
            r#"{"type":"control_cancel_request","request_id":"permission-1"}"#,
            r#"{"type":"control_cancel_request","request_id":"permission-1","session_id":"remote"}"#,
        ] {
            assert_eq!(
                adapter.classify(serde_json::from_str(raw).unwrap()),
                vec![AgentOutput::PermissionCancelled {
                    request_id: "permission-1".into(),
                }],
            );
        }
    }

    #[test]
    fn classify_assistant_message_is_visible() {
        let raw = json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "hi"}]
            }
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Visible(raw)]
        );
    }

    #[test]
    fn classify_user_message_is_visible() {
        let raw = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": "hello"}]
            }
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Visible(raw)]
        );
    }

    #[test]
    fn classify_prompt_suggestion_is_ephemeral() {
        let raw = json!({
            "type": "prompt_suggestion",
            "suggestion": "Run tests",
            "uuid": "u5",
            "session_id": "s5"
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Ephemeral(raw)]
        );
    }

    fn stream_event(event: serde_json::Value) -> serde_json::Value {
        json!({
            "type": "stream_event",
            "event": event,
            "parent_tool_use_id": null,
            "uuid": "u6",
            "session_id": "s6",
            "api_message_id": "msg_1"
        })
    }

    #[test]
    fn classify_stream_deltas_are_ephemeral() {
        let raw = stream_event(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "Hel"}
        }));
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Ephemeral(raw)]
        );
    }

    #[test]
    fn classify_stream_pings_and_signatures_are_dropped() {
        let mut adapter = ClaudeAdapter;
        for event in [
            json!({"type": "ping"}),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "signature_delta", "signature": "c2ln"}
            }),
        ] {
            assert_eq!(
                adapter.classify(stream_event(event)),
                vec![AgentOutput::Noop]
            );
        }
    }

    #[test]
    fn classify_requesting_status_is_dropped_but_compaction_is_visible() {
        let status = |s: &str| json!({"type": "system", "subtype": "status", "status": s, "uuid": "u7", "session_id": "s7"});
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(status("requesting")),
            vec![AgentOutput::Noop]
        );
        let compacting = status("compacting");
        assert_eq!(
            adapter.classify(compacting.clone()),
            vec![AgentOutput::Visible(compacting)]
        );
    }

    #[test]
    fn classify_ordinary_result_is_visible() {
        let raw = json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 100,
            "duration_api_ms": 200,
            "num_turns": 1,
            "result": "Done",
            "session_id": "abc",
            "total_cost_usd": 0.01
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Visible(raw)]
        );
    }

    #[test]
    fn classify_no_conversation_found_result_is_not_found() {
        // Exactly the shape `next_event` keys on: is_error + an errors entry
        // containing "No conversation found".
        let raw = json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "duration_ms": 0,
            "duration_api_ms": 0,
            "num_turns": 0,
            "session_id": "27934753-425a-4182-892c-6b1c15050c3f",
            "total_cost_usd": 0,
            "errors": ["No conversation found with session ID: d56965c9-c855-4042-a8f5-f12bbb14d6f6"]
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(adapter.classify(raw), vec![AgentOutput::NotFound]);
    }

    #[test]
    fn classify_error_result_without_no_conversation_is_visible() {
        // is_error but a *different* error string → still user-visible,
        // mirroring `next_event`'s `.any(... "No conversation found")` guard.
        let raw = json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "duration_ms": 0,
            "duration_api_ms": 0,
            "num_turns": 0,
            "session_id": "abc",
            "total_cost_usd": 0,
            "errors": ["Some other failure"]
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Visible(raw)]
        );
    }

    #[test]
    fn classify_can_use_tool_is_permission_request() {
        let raw = json!({
            "type": "control_request",
            "request_id": "perm-abc123",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Write",
                "input": {"file_path": "/tmp/hello.py", "content": "print('hi')"},
                "permission_suggestions": [
                    {"type": "setMode", "mode": "acceptEdits", "destination": "session"},
                    {"type": "addDirectories", "directories": ["/tmp"], "destination": "session"}
                ]
            }
        });
        let sent_suggestions = raw["request"]["permission_suggestions"].clone();
        let mut adapter = ClaudeAdapter;
        let out = adapter.classify(raw);
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::PermissionRequest {
                request_id,
                tool_name,
                input,
                suggestions,
            } => {
                assert_eq!(request_id, "perm-abc123");
                assert_eq!(tool_name, "Write");
                assert_eq!(input["file_path"], json!("/tmp/hello.py"));
                assert_eq!(input["content"], json!("print('hi')"));
                // Verbatim, including keys the typed SDK struct drops.
                assert_eq!(&json!(suggestions), &sent_suggestions);
            }
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    }

    #[test]
    fn classify_non_blocking_can_use_tool_does_not_request_permission() {
        let raw = json!({
            "type": "control_request",
            "request_id": "perm-informational",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Write",
                "input": {},
                "non_blocking": true
            }
        });
        assert_eq!(ClaudeAdapter.classify(raw), vec![AgentOutput::Noop]);
    }

    #[test]
    fn classify_non_can_use_tool_control_request_is_visible() {
        // An initialize control request is not a CanUseTool → forwarded verbatim.
        let raw = json!({
            "type": "control_request",
            "request_id": "init-1",
            "request": {"subtype": "initialize"}
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Visible(raw)]
        );
    }

    #[test]
    fn classify_control_response_is_noop() {
        let raw = json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": "req-1"}
        });
        let mut adapter = ClaudeAdapter;
        assert_eq!(adapter.classify(raw), vec![AgentOutput::Noop]);
    }

    #[test]
    fn classify_tool_progress_is_ephemeral_not_visible() {
        // The production heartbeat shape: a `-heartbeat-N` tool_use_id with the
        // running tool's base id in `parent_tool_use_id`, arriving every ~30s.
        let raw = json!({
            "type": "tool_progress",
            "tool_name": "Bash",
            "elapsed_time_seconds": 30.0,
            "parent_tool_use_id": "toolu_01abc",
            "tool_use_id": "toolu_01abc-heartbeat-0",
            "session_id": "01890000-0000-7000-8000-000000000001",
            "uuid": "01890000-0000-7000-8000-000000000002"
        });
        let mut adapter = ClaudeAdapter;
        let out = adapter.classify(raw);
        assert_eq!(out.len(), 1);
        match &out[0] {
            AgentOutput::ToolProgress {
                tool_use_id,
                parent_tool_use_id,
                tool_name,
                elapsed_time_seconds,
                subagent_type,
                subagent_retry,
            } => {
                assert_eq!(tool_use_id, "toolu_01abc-heartbeat-0");
                assert_eq!(parent_tool_use_id.as_deref(), Some("toolu_01abc"));
                assert_eq!(tool_name, "Bash");
                assert_eq!(*elapsed_time_seconds, 30.0);
                // An ordinary tool heartbeat carries neither sub-agent field.
                assert_eq!(*subagent_type, None);
                assert_eq!(*subagent_retry, None);
            }
            other => panic!("expected ToolProgress, got {other:?}"),
        }
        // The critical invariant: a heartbeat is NOT a Visible/persisted frame.
        assert!(
            !matches!(&out[0], AgentOutput::Visible(_)),
            "tool_progress must never classify as Visible — it would be persisted"
        );
    }

    #[test]
    fn classify_tool_progress_carries_subagent_type_and_retry() {
        // A `Task` sub-agent mid-retry (#1474): the classifier maps the SDK's
        // `subagent_type` / `subagent_retry` onto the portal's live-status
        // shape so the strip can say which agent is running and that it is
        // retrying rather than hung.
        let raw = json!({
            "type": "tool_progress",
            "tool_name": "Task",
            "elapsed_time_seconds": 90.0,
            "parent_tool_use_id": "toolu_01abc",
            "tool_use_id": "toolu_01abc-heartbeat-2",
            "session_id": "01890000-0000-7000-8000-000000000001",
            "uuid": "01890000-0000-7000-8000-000000000002",
            "subagent_type": "code-reviewer",
            "subagent_retry": {
                "agent_id": "agent_1",
                "attempt": 2,
                "max_retries": 3,
                "retry_delay_ms": 5000,
                "error_status": 529,
                "error_category": "overloaded"
            }
        });
        let mut adapter = ClaudeAdapter;
        let out = adapter.classify(raw);
        match &out[0] {
            AgentOutput::ToolProgress {
                subagent_type,
                subagent_retry,
                ..
            } => {
                assert_eq!(subagent_type.as_deref(), Some("code-reviewer"));
                let retry = subagent_retry.as_ref().expect("retry state");
                assert_eq!(retry.attempt, 2);
                assert_eq!(retry.max_retries, 3);
                assert_eq!(retry.error_category, "overloaded");
            }
            other => panic!("expected ToolProgress, got {other:?}"),
        }
    }

    #[test]
    fn classify_garbage_is_visible_no_panic() {
        let raw = json!({"totally": "unrecognized", "shape": [1, 2, 3]});
        let mut adapter = ClaudeAdapter;
        assert_eq!(
            adapter.classify(raw.clone()),
            vec![AgentOutput::Visible(raw)]
        );

        // A non-object value also must not panic.
        let scalar = json!(42);
        assert_eq!(
            adapter.classify(scalar.clone()),
            vec![AgentOutput::Visible(scalar)]
        );
    }
}
