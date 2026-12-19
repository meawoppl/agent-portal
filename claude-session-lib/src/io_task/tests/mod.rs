use super::*;
use session_lib::proxy_session::claude_frames::automated_user_echo_value;

#[cfg(unix)]
#[tokio::test]
async fn effort_change_is_acknowledged_before_prompt_and_auto_restores_default() {
    use std::process::Stdio;
    let script = r#"
import sys, json, select, os
def read_frame():
    data = bytearray()
    while True:
        byte = os.read(0, 1)
        if not byte:
            raise EOFError('stdin closed')
        if byte == b'\n':
            return json.loads(data)
        data.extend(byte)
for level, text in [('high', 'first'), (None, 'auto')]:
    request = read_frame()
    assert request['type'] == 'control_request', request
    assert request['request']['subtype'] == 'apply_flag_settings', request
    assert request['request']['settings'] == {'effortLevel': level}, request
    print(json.dumps({'type':'system','subtype':'init','session_id':'s','uuid':'u','model':'claude-opus-4-8','effort':level or 'medium','ultrathink_available':True}), flush=True)
    if select.select([sys.stdin], [], [], 0.1)[0]:
        raise RuntimeError('prompt arrived before acknowledgement')
    print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':request['request_id']}}), flush=True)
    user = read_frame()
    assert user['type'] == 'user', user
    assert user['message']['content'][0]['text'] == text, user
    print(json.dumps({'type':'result','subtype':'success','is_error':False,'duration_ms':1,'duration_api_ms':1,'num_turns':1,'session_id':'s','total_cost_usd':0,'result':text}), flush=True)
"#;
    let child = tokio::process::Command::new("python3")
        .args(["-u", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let client = ClaudeAsyncClient::new(child).unwrap();
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(claude_io_task(
        Uuid::new_v4(),
        false,
        client,
        command_rx,
        event_tx,
    ));
    for (text, effort) in [
        ("first", Some(shared::ReasoningEffort::High)),
        ("auto", None),
    ] {
        let (delivered, delivery) = oneshot::channel();
        command_tx
            .send(IoCommand::UserInput {
                text: text.into(),
                reasoning_effort: effort,
                delivered: Some(delivered),
                display_event: None,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), delivery)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut saw_capability = false;
            while let Some(event) = event_rx.recv().await {
                if let IoEvent::Classified(session_lib::AgentOutput::Visible(value)) = event {
                    if value.get("type").and_then(|kind| kind.as_str()) == Some("system") {
                        let capability: shared::claude_effort::ClaudeEffortCapability =
                            serde_json::from_value(value.clone()).unwrap();
                        assert!(capability.portal_effort_control);
                        saw_capability = true;
                    }
                    if value.get("type").and_then(|kind| kind.as_str()) == Some("result") {
                        assert!(
                            saw_capability,
                            "init capability must survive classification"
                        );
                        assert_eq!(
                            value.get("result").and_then(|value| value.as_str()),
                            Some(text)
                        );
                        return;
                    }
                }
            }
            panic!("result not received");
        })
        .await
        .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

// --- claude_control_response: neutral PermissionDecision → ControlResponse.
// Ported from the deleted `ClaudeAdapter::permission_response` tests; this is
// permission hot-path code so the characterization net moves with the logic.

#[test]
fn automation_provenance_preserves_literal_commands_and_human_inputs() {
    let session_id = Uuid::nil();
    let text = "/do-something @file";
    let input = claude_user_input(text.into(), session_id, true);
    let ClaudeInput::User(user) = input else {
        panic!("user input")
    };
    assert_eq!(user.text_not_typed, Some(true));
    let human = claude_user_echo_value(text.into(), session_id);
    assert!(!automated_display_input(&human));
    assert!(automated_display_input(&automated_user_echo_value(
        text.into(),
        session_id
    )));
    let portal = shared::PortalMessage::automated_prompt(text.into());
    assert_eq!(portal.agent_facing_text().as_deref(), Some(text));
    assert!(automated_display_input(&portal.to_json()));
    assert!(!automated_display_input(
        &shared::PortalMessage::text(text.into()).to_json()
    ));
    assert!(automated_display_input(
        &shared::PortalMessage::agent_message("codex".into(), session_id.to_string(), text.into())
            .to_json()
    ));
}

#[test]
fn control_response_allow_uses_empty_input_by_default() {
    let resp = claude_control_response(
        "req-1",
        PermissionDecision {
            allow: true,
            ..Default::default()
        },
    );
    let v = serde_json::to_value(&resp).unwrap();
    let inner = &v["response"];
    assert_eq!(inner["subtype"], serde_json::json!("success"));
    assert_eq!(inner["request_id"], serde_json::json!("req-1"));
    assert_eq!(inner["response"]["behavior"], serde_json::json!("allow"));
    // input defaults to an empty object.
    assert_eq!(inner["response"]["updatedInput"], serde_json::json!({}));
    assert!(inner["response"].get("updatedPermissions").is_none());
}

#[test]
fn control_response_allow_with_modified_input_and_remember() {
    let perm =
        serde_json::to_value(claude_codes::Permission::allow_tool("Bash", "npm test")).unwrap();
    let resp = claude_control_response(
        "req-2",
        PermissionDecision {
            allow: true,
            modified_input: Some(serde_json::json!({"command": "npm test"})),
            remember: vec![perm],
            human_decision: None,
            reason: None,
        },
    );
    let result = &serde_json::to_value(&resp).unwrap()["response"]["response"];
    assert_eq!(result["behavior"], serde_json::json!("allow"));
    assert_eq!(
        result["updatedInput"],
        serde_json::json!({"command": "npm test"})
    );
    assert_eq!(
        result["updatedPermissions"][0]["type"],
        serde_json::json!("addRules")
    );
    assert_eq!(
        result["updatedPermissions"][0]["rules"][0]["toolName"],
        serde_json::json!("Bash")
    );
}

#[test]
fn control_response_deny_uses_reason_with_default() {
    let explicit = serde_json::to_value(claude_control_response(
        "req-3",
        PermissionDecision {
            allow: false,
            reason: Some("nope".to_string()),
            ..Default::default()
        },
    ))
    .unwrap();
    assert_eq!(
        explicit["response"]["response"]["behavior"],
        serde_json::json!("deny")
    );
    assert_eq!(
        explicit["response"]["response"]["message"],
        serde_json::json!("nope")
    );

    // Default reason mirrors the old respond_permission "User denied".
    let defaulted = serde_json::to_value(claude_control_response(
        "req-4",
        PermissionDecision {
            allow: false,
            ..Default::default()
        },
    ))
    .unwrap();
    assert_eq!(
        defaulted["response"]["response"]["message"],
        serde_json::json!("User denied")
    );
}

/// Pins the wiring this module relies on: a `Task` tool's result is a
/// `ClaudeOutput::User` whose `tool_use_result` parses to a typed
/// `SubagentResult`, exposing the `total_tokens` we sum into the per-turn
/// subagent rollup (claude-codes 2.1.159, #169). If the SDK reshapes this,
/// the per-turn `subagent_tokens` would silently fall back to 0 — so lock it.
#[test]
fn subagent_result_total_tokens_is_readable_from_task_result_user_frame() {
    let frame = serde_json::json!({
        "type": "user",
        "session_id": "00000000-0000-0000-0000-000000000000",
        "message": { "role": "user", "content": [] },
        "tool_use_result": {
            "status": "completed",
            "agentType": "general-purpose",
            "totalTokens": 12345
        }
    });
    let output: ClaudeOutput = serde_json::from_value(frame).expect("parses as ClaudeOutput");
    let ClaudeOutput::User(user) = output else {
        panic!("expected a user frame");
    };
    let sub = user.subagent_result().expect("typed SubagentResult");
    assert_eq!(sub.total_tokens, Some(12345));
}

/// Locks the rollup semantics the per-turn attribution relies on
/// (claude-codes 2.1.160, #1275): Task results are deduped by agentId,
/// so a frame replayed on resume contributes zero to a later
/// turn-boundary diff — and results lacking an agentId/totalTokens
/// (arbitrary tool_use_result objects) don't count at all.
#[test]
fn subagent_rollup_dedupes_replayed_task_results_by_agent_id() {
    let task_result = |agent_id: &str, tokens: u64| {
        serde_json::from_value::<ClaudeOutput>(serde_json::json!({
            "type": "user",
            "session_id": "00000000-0000-0000-0000-000000000000",
            "message": { "role": "user", "content": [] },
            "tool_use_result": {
                "status": "completed",
                "agentId": agent_id,
                "totalTokens": tokens
            }
        }))
        .expect("parses as ClaudeOutput")
    };

    let mut rollup = claude_codes::SubagentUsageRollup::default();
    rollup.observe(&task_result("agent-a", 1000));
    assert_eq!(rollup.subagent_tokens, 1000);

    // Turn boundary: snapshot, then replay the SAME result (resume).
    let at_turn_start = rollup.subagent_tokens;
    rollup.observe(&task_result("agent-a", 1000));
    assert_eq!(
        rollup.subagent_tokens, at_turn_start,
        "replayed Task result must not re-count"
    );

    // A genuinely new subagent in this turn is attributed by the diff.
    rollup.observe(&task_result("agent-b", 500));
    assert_eq!(rollup.subagent_tokens - at_turn_start, 500);
}

fn user_output_with_content(content: serde_json::Value) -> ClaudeOutput {
    serde_json::from_value(serde_json::json!({
        "type": "user",
        "session_id": "00000000-0000-0000-0000-000000000000",
        "message": {
            "role": "user",
            "content": content,
        },
    }))
    .expect("valid user output")
}

fn text_user_output(text: &str) -> ClaudeOutput {
    user_output_with_content(serde_json::json!([
        { "type": "text", "text": text }
    ]))
}

/// The typed `ClaudeInput::interrupt` (claude-codes 2.1.220, SDK #218) must
/// serialize to the exact envelope this code used to hand-build as raw JSON:
/// a `control_request` carrying a unique `request_id` and a
/// `{"subtype":"interrupt"}` payload. A bare `{"subtype":"interrupt"}` — what
/// the pre-#218 constructor emitted — is silently ignored by the CLI, so this
/// pins the shape rather than trusting the swap.
#[test]
fn interrupt_serializes_as_a_control_request() {
    let value = serde_json::to_value(interrupt_input()).expect("serialize");
    assert_eq!(value["type"], "control_request");
    assert_eq!(value["request"]["subtype"], "interrupt");
    let request_id = value["request_id"].as_str().expect("request_id present");
    assert!(
        request_id.starts_with("interrupt-"),
        "unexpected request id: {request_id}"
    );
    // Unique per call, so a second interrupt can't be mistaken for a replay.
    let other = serde_json::to_value(interrupt_input()).expect("serialize");
    assert_ne!(value["request_id"], other["request_id"]);
}

#[test]
fn typed_usage_reset_wins_over_text_and_needs_no_banner() {
    let mut frame = assistant_frame(
        "claude-opus-4-8",
        Some("New limit wording; resets 5pm (America/Los_Angeles)"),
        false,
    );
    frame["api_error"] = serde_json::Value::String("usage_limit_reached".into());
    frame["api_error_params"] =
        serde_json::from_str(r#"{"rate_limit_info":{"status":"rejected","resetsAt":1893456000}}"#)
            .unwrap();
    let asst = parse_assistant(frame.clone());
    assert_eq!(
        assistant_usage_limit(&asst).unwrap().0,
        "2030-01-01T00:00:00+00:00"
    );
    frame["message"]["content"] = serde_json::Value::Array(vec![]);
    assert_eq!(
        assistant_usage_limit(&parse_assistant(frame)).unwrap().0,
        "2030-01-01T00:00:00+00:00"
    );
}

#[test]
fn typed_other_error_cannot_schedule_a_quoted_usage_banner() {
    let mut frame = assistant_frame(
        "claude-opus-4-8",
        Some("You've hit your limit · resets 5pm (America/Los_Angeles)"),
        false,
    );
    frame["api_error"] = serde_json::Value::String("media_removed".into());
    assert!(assistant_usage_limit(&parse_assistant(frame)).is_none());
}

fn assistant_frame(model: &str, text: Option<&str>, usage: bool) -> serde_json::Value {
    let content = match text {
        Some(t) => serde_json::json!([{"type": "text", "text": t}]),
        None => serde_json::json!([{"type": "tool_use", "id": "toolu_1",
                                        "name": "Bash", "input": {}}]),
    };
    let mut message = serde_json::json!({
        "id": "msg_1", "role": "assistant", "model": model, "content": content,
    });
    if usage {
        message["usage"] = serde_json::json!({
            "input_tokens": 10, "output_tokens": 1,
            "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3,
        });
    }
    serde_json::json!({"type": "assistant", "message": message,
                           "session_id": "01890000-0000-7000-8000-000000000001"})
}

fn parse_assistant(v: serde_json::Value) -> claude_codes::io::AssistantMessage {
    match serde_json::from_value::<ClaudeOutput>(v).expect("parse") {
        ClaudeOutput::Assistant(a) => a,
        other => panic!("expected assistant, got {other:?}"),
    }
}

fn parse_output(v: serde_json::Value) -> ClaudeOutput {
    serde_json::from_value(v).expect("valid Claude output")
}

#[test]
fn fresh_start_guard_drops_user_voiced_assistant_suggestions_without_interrupting() {
    let output = parse_output(assistant_frame(
        "claude-opus-5-5",
        Some("Can you explain the cone-search in src/extraction.rs?"),
        true,
    ));
    assert!(should_drop_fresh_start_output(&output));
    assert!(!should_interrupt_fresh_start_output(&output));
}

#[test]
fn fresh_start_guard_interrupts_pre_input_tool_use() {
    let output = parse_output(assistant_frame("claude-opus-5-5", None, true));
    assert!(should_drop_fresh_start_output(&output));
    assert!(should_interrupt_fresh_start_output(&output));
}

#[test]
fn fresh_start_guard_allows_typed_prompt_suggestions() {
    let output = parse_output(serde_json::json!({
        "type": "prompt_suggestion",
        "suggestion": "Can you explain the cone-search in src/extraction.rs?",
        "uuid": "u5",
        "session_id": "01890000-0000-7000-8000-000000000001"
    }));
    assert!(!should_drop_fresh_start_output(&output));
    assert!(!should_interrupt_fresh_start_output(&output));
}

/// The context anchor is the CLI's `pro` form: input + cache_creation +
/// cache_read, EXCLUDING output (#1517).
#[test]
fn context_snapshot_excludes_output_tokens() {
    let asst = parse_assistant(assistant_frame("claude-opus-4-8", Some("hi"), true));
    let usage = asst.message.usage.as_ref().expect("usage");
    // 10 + 2 + 3 = 15; the output token is deliberately not counted.
    assert_eq!(context_snapshot_tokens(usage), 15);
}

#[test]
fn result_usage_reports_thinking_tokens_with_legacy_fallback() {
    let usage: claude_codes::io::UsageInfo = serde_json::from_value(serde_json::json!({
        "input_tokens": 10,
        "output_tokens": 20,
        "output_tokens_details": { "thinking_tokens": 12 }
    }))
    .expect("usage");
    assert_eq!(result_thinking_tokens(Some(&usage)), 12);

    let legacy: claude_codes::io::UsageInfo = serde_json::from_value(serde_json::json!({
        "input_tokens": 10,
        "output_tokens": 20
    }))
    .expect("legacy usage");
    assert_eq!(result_thinking_tokens(Some(&legacy)), 0);
    assert_eq!(result_thinking_tokens(None), 0);
}

#[test]
fn reported_window_uses_cli_resolved_model_usage() {
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "claude-opus-4-8".to_string(),
        claude_codes::io::ModelUsageEntry {
            context_window: 1_000_000,
            ..Default::default()
        },
    );

    assert_eq!(
        reported_model_context_window(Some(&entries), Some("claude-opus-4-8")),
        Some(1_000_000)
    );
    // Model identifiers originate at different frames; tolerate casing
    // drift without guessing between genuinely different model keys.
    assert_eq!(
        reported_model_context_window(Some(&entries), Some("CLAUDE-OPUS-4-8")),
        Some(1_000_000)
    );
}

#[test]
fn reported_window_rejects_missing_or_zero_values() {
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "claude-sonnet-4-6".to_string(),
        claude_codes::io::ModelUsageEntry::default(),
    );

    assert_eq!(
        reported_model_context_window(Some(&entries), Some("claude-sonnet-4-6")),
        None
    );
    assert_eq!(
        reported_model_context_window(Some(&entries), Some("claude-opus-4-8")),
        None
    );
    assert_eq!(reported_model_context_window(Some(&entries), None), None);
}

/// CLI-injected frames must never anchor context: the synthetic model, and
/// the interrupt / tool-rejection notices (the CLI's `_mt` set).
#[test]
fn synthetic_frames_cannot_anchor_context() {
    // Real reply anchors.
    assert!(can_anchor_context(&parse_assistant(assistant_frame(
        "claude-opus-4-8",
        Some("a real answer"),
        true
    ))));
    // The `<synthetic>` model never anchors, whatever its text.
    assert!(!can_anchor_context(&parse_assistant(assistant_frame(
        SYNTHETIC_MODEL,
        Some("a real answer"),
        true
    ))));
    // Each known injected text is excluded.
    for text in SYNTHETIC_ASSISTANT_TEXTS {
        assert!(
            !can_anchor_context(&parse_assistant(assistant_frame(
                "claude-opus-4-8",
                Some(text),
                true
            ))),
            "should not anchor: {text}"
        );
    }
}

#[test]
fn synthetic_model_cannot_replace_turn_model() {
    assert!(is_reportable_model("claude-opus-4-8"));
    assert!(!is_reportable_model(""));
    assert!(!is_reportable_model(SYNTHETIC_MODEL));
}

/// The exclusion only inspects the FIRST content block, matching the CLI —
/// so a genuine reply that merely quotes one of those strings still anchors,
/// and a tool-use-first frame is unaffected.
#[test]
fn context_anchor_only_inspects_the_first_block() {
    let quoting = format!("Here is what happened: {}", SYNTHETIC_ASSISTANT_TEXTS[0]);
    assert!(can_anchor_context(&parse_assistant(assistant_frame(
        "claude-opus-4-8",
        Some(&quoting),
        true
    ))));
    // Leading tool_use block (no text first) anchors normally.
    assert!(can_anchor_context(&parse_assistant(assistant_frame(
        "claude-opus-4-8",
        None,
        true
    ))));
}

#[test]
fn claude_user_echo_value_roundtrips_as_plain_user_output() {
    let value = claude_user_echo_value("hello portal".to_string(), Uuid::nil());
    let output: ClaudeOutput = serde_json::from_value(value).expect("synthetic output parses");
    assert_eq!(
        plain_user_echo_text(&output).as_deref(),
        Some("hello portal")
    );
}

#[test]
fn synthetic_user_echo_prefers_display_event_and_suppresses_private_prompts() {
    let display = serde_json::json!({"type": "portal", "message": "agent card"});
    assert_eq!(
        synthetic_user_echo_value("agent-facing", Some(Box::new(display.clone())), Uuid::nil()),
        Some(display)
    );
    assert!(synthetic_user_echo_value(
        "<system-reminder>hidden</system-reminder>",
        None,
        Uuid::nil()
    )
    .is_none());
    assert!(synthetic_user_echo_value("   \n\t", None, Uuid::nil()).is_none());
}

fn state_with_drops(texts: &[&str]) -> ClaudeIoState {
    ClaudeIoState {
        pending_echo_drops: texts
            .iter()
            .map(|t| EchoDropMarker {
                expected_text: t.to_string(),
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn pending_echo_drop_markers_are_fifo() {
    let mut state = state_with_drops(&["first", "second"]);

    assert!(state.should_drop_user_echo(&text_user_output("first")));
    assert_eq!(state.pending_echo_drops.len(), 1);
    assert!(state.should_drop_user_echo(&text_user_output("second")));
    assert!(state.pending_echo_drops.is_empty());
}

#[test]
fn pending_echo_marker_drops_mismatched_plain_echo_but_not_future_frames() {
    let mut state = state_with_drops(&["expected"]);

    assert!(state.should_drop_user_echo(&text_user_output("changed by cli")));
    assert!(state.pending_echo_drops.is_empty());
    assert!(!state.should_drop_user_echo(&text_user_output("future legitimate user frame")));
}

#[test]
fn stale_echo_markers_clear_at_turn_boundary() {
    let mut state = state_with_drops(&["never echoed"]);
    state.clear_stale_echo_markers();
    assert!(state.pending_echo_drops.is_empty());
}

#[test]
fn system_reminder_and_empty_user_echoes_drop_without_marker() {
    let mut state = ClaudeIoState::default();
    assert!(state.should_drop_user_echo(&text_user_output(
        "<system-reminder>hidden</system-reminder>"
    )));
    assert!(state.should_drop_user_echo(&text_user_output(" \n\t ")));
}

#[test]
fn unconditional_echo_drops_do_not_consume_pending_marker() {
    let mut state = state_with_drops(&["real prompt"]);

    assert!(state.should_drop_user_echo(&text_user_output(" \n\t ")));
    assert_eq!(state.pending_echo_drops.len(), 1);

    assert!(state.should_drop_user_echo(&text_user_output(
        "<system-reminder>hidden</system-reminder>"
    )));
    assert_eq!(state.pending_echo_drops.len(), 1);

    assert!(state.should_drop_user_echo(&text_user_output("real prompt")));
    assert!(state.pending_echo_drops.is_empty());
}

#[test]
fn structured_user_frames_are_not_plain_echoes() {
    let mut state = state_with_drops(&["next prompt"]);
    let tool_result = user_output_with_content(serde_json::json!([
        {
            "type": "tool_result",
            "tool_use_id": "tool-1",
            "content": "ok"
        }
    ]));
    assert!(!state.should_drop_user_echo(&tool_result));
    assert_eq!(state.pending_echo_drops.len(), 1);

    let no_blocks = user_output_with_content(serde_json::json!([]));
    assert!(!state.should_drop_user_echo(&no_blocks));
    assert_eq!(state.pending_echo_drops.len(), 1);
}

#[test]
fn rate_limit_retry_counter_advances_then_resets_on_fresh_input() {
    // The retry machine, previously buried in the select-loop, is now a
    // pure transition. A fresh user input must reset the retry budget.
    let mut state = ClaudeIoState::default();
    state.set_last_input(ClaudeInput::user_message(
        "do the thing".to_string(),
        Uuid::nil(),
    ));

    // First rate-limited terminator → attempt 1, backoff window [0, 2].
    state.note_rate_limited_turn();
    match state.on_rate_limit_terminator() {
        RateLimitDecision::Retry {
            exp_cap,
            attempt,
            max,
            ..
        } => {
            assert_eq!(attempt, 1);
            assert_eq!(exp_cap, 2);
            assert_eq!(max, MAX_RATE_LIMIT_RETRIES);
        }
        other => panic!("expected Retry, got {other:?}"),
    }
    // The latch was cleared by the terminator.
    assert!(!state.current_turn_was_rate_limited());

    // Second consecutive rate-limited terminator → attempt 2, window [0, 4].
    state.note_rate_limited_turn();
    match state.on_rate_limit_terminator() {
        RateLimitDecision::Retry {
            exp_cap, attempt, ..
        } => {
            assert_eq!(attempt, 2);
            assert_eq!(exp_cap, 4);
        }
        other => panic!("expected Retry, got {other:?}"),
    }

    // A fresh user input resets the budget: the next rate-limited
    // terminator restarts at attempt 1.
    state.reset_turn_retry_state();
    state.note_rate_limited_turn();
    match state.on_rate_limit_terminator() {
        RateLimitDecision::Retry { attempt, .. } => assert_eq!(attempt, 1),
        other => panic!("expected Retry, got {other:?}"),
    }
}

#[test]
fn rate_limit_terminator_without_prior_input_does_nothing() {
    let mut state = ClaudeIoState::default();
    assert!(matches!(
        state.on_rate_limit_terminator(),
        RateLimitDecision::NoInput
    ));
}

#[test]
fn rate_limit_gives_up_after_max_retries_then_resets_counter() {
    let mut state = ClaudeIoState::default();
    state.set_last_input(ClaudeInput::user_message(
        "retry me".to_string(),
        Uuid::nil(),
    ));

    // Exhaust the budget: attempts climb from 1 to MAX.
    for _ in 0..MAX_RATE_LIMIT_RETRIES {
        assert!(matches!(
            state.on_rate_limit_terminator(),
            RateLimitDecision::Retry { .. }
        ));
    }
    // Now at the cap → give up, reporting the attempt count, and reset.
    match state.on_rate_limit_terminator() {
        RateLimitDecision::GiveUp { attempts } => {
            assert_eq!(attempts, MAX_RATE_LIMIT_RETRIES);
        }
        other => panic!("expected GiveUp, got {other:?}"),
    }
    // Counter reset: a subsequent terminator retries from attempt 1 again.
    match state.on_rate_limit_terminator() {
        RateLimitDecision::Retry { attempt, .. } => assert_eq!(attempt, 1),
        other => panic!("expected Retry, got {other:?}"),
    }
}

#[test]
fn successful_result_clears_session_limit_and_rate_limit_latches() {
    let mut state = ClaudeIoState::default();
    state.note_rate_limited_turn();
    state.note_session_limit("2026-01-01T00:00:00Z".to_string(), "banner".to_string());
    assert!(state.current_turn_was_rate_limited());
    assert!(state.has_pending_session_limit());

    state.reset_turn_retry_state();
    assert!(!state.current_turn_was_rate_limited());
    assert!(!state.has_pending_session_limit());
    assert!(state.take_session_limit().is_none());
}

#[test]
fn parse_limit_time_accepts_the_cli_time_formats() {
    // The CLI renders reset times in a handful of am/pm shapes; each must
    // parse so the continuation timer lands at the right hour.
    // Claude emits both hour-only ("resets 5pm") and minute-bearing
    // reset times; accept spacing and case differences too.
    let cases = [
        ("5pm", NaiveTime::from_hms_opt(17, 0, 0)),
        ("12am", NaiveTime::from_hms_opt(0, 0, 0)),
        ("12 pm", NaiveTime::from_hms_opt(12, 0, 0)),
        ("3:00pm", NaiveTime::from_hms_opt(15, 0, 0)),
        ("3:00 pm", NaiveTime::from_hms_opt(15, 0, 0)),
        ("3:00 PM", NaiveTime::from_hms_opt(15, 0, 0)),
        ("12:30am", NaiveTime::from_hms_opt(0, 30, 0)),
        ("11:59pm", NaiveTime::from_hms_opt(23, 59, 0)),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_limit_time(input), expected, "input: {input:?}");
    }
}

#[test]
fn parse_limit_time_rejects_garbage() {
    assert!(parse_limit_time("").is_none());
    assert!(parse_limit_time("noon").is_none());
    assert!(parse_limit_time("25:00pm").is_none());
}

#[test]
fn parse_usage_limit_reset_ignores_unrelated_text() {
    assert!(parse_usage_limit_reset("just a normal assistant reply").is_none());
    assert!(
        parse_usage_limit_reset("You've hit your patience · resets 5pm (America/Los_Angeles)")
            .is_none()
    );
}

#[test]
fn parse_usage_limit_reset_returns_none_without_resets_clause() {
    // Has the limit banner but no parseable "resets … (TZ)" clause.
    assert!(parse_usage_limit_reset("You've hit your session limit. Try again later.").is_none());
}

#[test]
fn parse_usage_limit_reset_accepts_current_claude_pause_labels() {
    for label in USAGE_LIMIT_LABELS {
        let text = format!("You've hit your {label} · resets 5pm (America/Los_Angeles)");
        let reset = parse_usage_limit_reset(&text)
            .unwrap_or_else(|| panic!("should parse quota label {label:?}"));
        let parsed = chrono::DateTime::parse_from_rfc3339(&reset).expect("valid rfc3339");
        assert!(parsed.with_timezone(&Utc) > Utc::now());
    }

    let out_of_credits = "You're out of usage credits · resets 5pm (America/Los_Angeles)";
    assert!(parse_usage_limit_reset(out_of_credits).is_some());
}

#[test]
fn parse_usage_limit_reset_yields_future_rfc3339() {
    // A well-formed banner must produce a valid, future-dated UTC instant
    // (the parser always rolls forward to the next occurrence of the time).
    let text = "You've hit your session limit · resets 3:00pm (America/New_York)";
    let reset = parse_usage_limit_reset(text).expect("should parse a reset time");
    let parsed = chrono::DateTime::parse_from_rfc3339(&reset).expect("valid rfc3339");
    assert!(
        parsed.with_timezone(&Utc) > Utc::now(),
        "reset {reset} should be in the future"
    );
}
