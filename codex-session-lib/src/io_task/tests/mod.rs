fn pairs(kv: &[(&str, &str)]) -> Vec<(String, String)> {
    kv.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

#[test]
fn portal_defaults_exclude_no_color() {
    let out = with_portal_config_defaults(Vec::new());
    assert_eq!(
        out,
        pairs(&[("shell_environment_policy.exclude", r#"["NO_COLOR"]"#)])
    );
}

/// codex rejects `filters` alongside `exclude`, so appending our default
/// to a caller's policy would break the launch.
#[test]
fn a_caller_supplied_policy_is_left_alone() {
    let given = pairs(&[(
        "shell_environment_policy.filters",
        r#"{NO_COLOR="exclude"}"#,
    )]);
    assert_eq!(with_portal_config_defaults(given.clone()), given);
}

use super::*;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

#[test]
fn fork_params_keep_parent_thread_and_optional_turn_cut() {
    let config = SessionConfig {
        fork_from_session_id: Some(uuid::Uuid::from_u128(1)),
        codex_fork_from_thread_id: Some("parent-thread".into()),
        codex_fork_last_turn_id: Some("turn-7".into()),
        claude_conversation_id: None,
        claude_fork_from_conversation_id: None,
        working_directory: "/tmp/fork-worktree".into(),
        ..Default::default()
    };
    let params = codex_fork_params(&config, None).expect("fork params");
    assert_eq!(params.thread_id, "parent-thread");
    assert_eq!(params.last_turn_id.as_deref(), Some("turn-7"));
    assert_eq!(params.cwd.as_deref(), Some("/tmp/fork-worktree"));
    assert!(codex_fork_params(&SessionConfig::default(), None).is_none());

    let resumed = SessionConfig {
        resume: true,
        ..config
    };
    assert!(codex_fork_params(&resumed, None).is_none());
}

/// Neutral `PermissionDecision` → Codex approval response. Ported from the
/// deleted `respond_permission` codex branch — approval is a coarse
/// accept/decline, so only `allow` matters.
#[test]
fn codex_approval_result_maps_allow_to_accept_decline() {
    let accept = codex_approval_result(
        &PermissionDecision {
            allow: true,
            ..Default::default()
        },
        CodexApprovalResponseKind::AcceptDecline,
    );
    assert_eq!(accept["decision"], serde_json::json!("accept"));

    let decline = codex_approval_result(
        &PermissionDecision {
            allow: false,
            reason: Some("nope".to_string()),
            ..Default::default()
        },
        CodexApprovalResponseKind::AcceptDecline,
    );
    assert_eq!(decline["decision"], serde_json::json!("decline"));
}

#[test]
fn codex_approval_result_maps_exec_and_patch_to_approved_denied() {
    let approve = PermissionDecision {
        allow: true,
        ..Default::default()
    };
    let deny = PermissionDecision {
        allow: false,
        ..Default::default()
    };

    let exec_approved =
        codex_approval_result(&approve, CodexApprovalResponseKind::ExecApprovedDenied);
    assert_eq!(exec_approved["decision"], serde_json::json!("approved"));
    // Codex 0.143.5+ denies carry a rejection message:
    // `{"decision":{"denied":{"rejection":...}}}`. With no user comment,
    // `rejection_text` supplies the neutral default.
    let exec_denied = codex_approval_result(&deny, CodexApprovalResponseKind::ExecApprovedDenied);
    assert_eq!(
        exec_denied["decision"],
        serde_json::json!({ "denied": { "rejection": "Denied by user" } })
    );

    let patch_approved = codex_approval_result(
        &approve,
        CodexApprovalResponseKind::ApplyPatchApprovedDenied,
    );
    assert_eq!(patch_approved["decision"], serde_json::json!("approved"));
    let patch_denied =
        codex_approval_result(&deny, CodexApprovalResponseKind::ApplyPatchApprovedDenied);
    assert_eq!(
        patch_denied["decision"],
        serde_json::json!({ "denied": { "rejection": "Denied by user" } })
    );

    // A user's deny comment flows through as the rejection text.
    let deny_with_reason = PermissionDecision {
        allow: false,
        reason: Some("looks unsafe".to_string()),
        ..Default::default()
    };
    let exec_denied_reason = codex_approval_result(
        &deny_with_reason,
        CodexApprovalResponseKind::ExecApprovedDenied,
    );
    assert_eq!(
        exec_denied_reason["decision"],
        serde_json::json!({ "denied": { "rejection": "looks unsafe" } })
    );
}

#[test]
fn approval_response_kind_distinguishes_codex_protocol_families() {
    let exec_req: codex_codes::ExecCommandApprovalParams =
        serde_json::from_value(serde_json::json!({
            "callId": "c",
            "conversationId": "cv",
            "command": ["ls"],
            "cwd": "/tmp"
        }))
        .unwrap();
    let exec = ServerMessage::Request {
        id: codex_codes::RequestId::Integer(7),
        request: ServerRequest::ExecCommandApproval(exec_req),
    };
    assert_eq!(
        approval_response_kind(&exec),
        Some((
            "7".to_string(),
            CodexApprovalResponseKind::ExecApprovedDenied
        ))
    );

    let cmd_req: codex_codes::CommandExecutionRequestApprovalParams =
        serde_json::from_value(serde_json::json!({
            "itemId": "i",
            "command": "ls",
            "cwd": "/tmp",
            "startedAtMs": 0,
            "threadId": "t",
            "turnId": "tu"
        }))
        .unwrap();
    let cmd = ServerMessage::Request {
        id: codex_codes::RequestId::Integer(8),
        request: ServerRequest::CmdExecApproval(cmd_req),
    };
    assert_eq!(
        approval_response_kind(&cmd),
        Some(("8".to_string(), CodexApprovalResponseKind::AcceptDecline))
    );
}

#[test]
fn configured_codex_model_prefers_config_override() {
    let overrides = vec![("model".to_string(), "gpt-5.4".to_string())];
    let trailing = strings(&["--model", "gpt-5.3"]);

    assert_eq!(
        configured_codex_model(&overrides, &trailing).as_deref(),
        Some("gpt-5.4")
    );
}

#[test]
fn configured_codex_model_reads_long_flag() {
    let overrides = Vec::new();
    let trailing = strings(&["--model", "gpt-5.3-codex"]);

    assert_eq!(
        configured_codex_model(&overrides, &trailing).as_deref(),
        Some("gpt-5.3-codex")
    );
}

#[test]
fn configured_codex_model_reads_equals_flag() {
    let overrides = Vec::new();
    let trailing = strings(&["--model=gpt-5.3-codex-spark"]);

    assert_eq!(
        configured_codex_model(&overrides, &trailing).as_deref(),
        Some("gpt-5.3-codex-spark")
    );
}

#[test]
fn configured_codex_model_ignores_blank_values() {
    let overrides = vec![("model".to_string(), " ".to_string())];
    let trailing = strings(&["--model", ""]);

    assert!(configured_codex_model(&overrides, &trailing).is_none());
}

#[test]
fn configured_codex_model_ignores_unknown_values() {
    let overrides = vec![("model".to_string(), "unknown".to_string())];
    let trailing = strings(&[]);

    assert!(configured_codex_model(&overrides, &trailing).is_none());
}

#[test]
fn turn_start_params_omits_reasoning_effort_by_default() {
    let params = turn_start_params("thread", "hello".to_string(), None);

    assert!(params.effort.is_none());
}

#[test]
fn turn_start_params_maps_reasoning_effort() {
    let params = turn_start_params(
        "thread",
        "hello".to_string(),
        Some(shared::ReasoningEffort::Xhigh),
    );

    assert_eq!(params.effort.as_ref().map(|e| e.0.as_str()), Some("xhigh"));
}

fn usage(
    total: i64,
    input: i64,
    cached: i64,
    output: i64,
    reasoning: i64,
) -> codex_codes::TokenUsageBreakdown {
    codex_codes::TokenUsageBreakdown {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_input_tokens: Some(0),
        output_tokens: output,
        reasoning_output_tokens: reasoning,
        total_tokens: total,
    }
}

#[test]
fn subagent_tracker_counts_child_thread_usage_during_parent_turn() {
    let mut tracker = CodexSubagentTokenTracker::new("parent-thread".to_string());
    tracker.observe_thread_started("child-thread", Some("parent-thread"));

    tracker.start_parent_turn();
    tracker.observe_token_usage("child-thread", "child-turn-1", &usage(37, 0, 0, 0, 0));
    tracker.observe_token_usage("child-thread", "child-turn-2", &usage(11, 0, 0, 0, 0));

    assert_eq!(tracker.take_current_turn_tokens(), 48);
    tracker.end_parent_turn();
}

#[test]
fn subagent_tracker_uses_last_usage_per_child_turn() {
    let mut tracker = CodexSubagentTokenTracker::new("parent-thread".to_string());
    tracker.observe_thread_started("child-thread", Some("parent-thread"));

    tracker.start_parent_turn();
    tracker.observe_token_usage("child-thread", "child-turn", &usage(37, 0, 0, 0, 0));
    tracker.observe_token_usage("child-thread", "child-turn", &usage(41, 0, 0, 0, 0));

    assert_eq!(tracker.take_current_turn_tokens(), 41);
}

#[test]
fn subagent_tracker_ignores_parent_sibling_and_inactive_usage() {
    let mut tracker = CodexSubagentTokenTracker::new("parent-thread".to_string());
    tracker.observe_thread_started("child-thread", Some("parent-thread"));
    tracker.observe_thread_started("sibling-thread", Some("other-parent"));

    tracker.observe_token_usage("child-thread", "child-turn", &usage(100, 0, 0, 0, 0));
    tracker.start_parent_turn();
    tracker.observe_token_usage("parent-thread", "parent-turn", &usage(100, 0, 0, 0, 0));
    tracker.observe_token_usage("sibling-thread", "sibling-turn", &usage(100, 0, 0, 0, 0));
    tracker.observe_token_usage("unknown-thread", "unknown-turn", &usage(100, 0, 0, 0, 0));

    assert_eq!(tracker.take_current_turn_tokens(), 0);
}

#[test]
fn subagent_tracker_resets_on_new_parent_turn() {
    let mut tracker = CodexSubagentTokenTracker::new("parent-thread".to_string());
    tracker.observe_thread_started("child-thread", Some("parent-thread"));

    tracker.start_parent_turn();
    tracker.observe_token_usage("child-thread", "child-turn", &usage(7, 0, 0, 0, 0));
    assert_eq!(tracker.take_current_turn_tokens(), 7);
    tracker.end_parent_turn();

    tracker.start_parent_turn();
    assert_eq!(tracker.take_current_turn_tokens(), 0);
}

#[test]
fn token_breakdown_total_falls_back_when_total_tokens_missing() {
    assert_eq!(token_breakdown_total(&usage(0, 10, 3, 5, 2)), 20);
}

#[test]
fn route_user_input_starts_turn_when_idle() {
    assert_eq!(route_user_input(false, None), InputRouting::StartTurn);
    // A stale turn id with no active turn is still a fresh start.
    assert_eq!(
        route_user_input(false, Some("turn-1")),
        InputRouting::StartTurn
    );
}

#[test]
fn route_user_input_steers_active_turn_with_known_id() {
    assert_eq!(
        route_user_input(true, Some("turn-1")),
        InputRouting::Steer("turn-1".to_string())
    );
}

#[test]
fn route_user_input_queues_active_turn_without_known_id() {
    // turn/started not yet observed → no expectedTurnId → can't steer.
    assert_eq!(route_user_input(true, None), InputRouting::Queue);
    // An empty turn id is unusable as expectedTurnId (required non-empty).
    assert_eq!(route_user_input(true, Some("")), InputRouting::Queue);
}

fn queued_prompt(text: &str) -> QueuedPrompt {
    (text.to_string(), None, None, None)
}

#[test]
fn state_route_input_mirrors_route_user_input() {
    let mut state = CodexIoState::default();
    // Idle → start.
    assert_eq!(state.route_input(), InputRouting::StartTurn);
    // Active but no observed turn id → queue.
    state.set_turn_active(true);
    assert_eq!(state.route_input(), InputRouting::Queue);
    // Active with a known, non-empty turn id → steer.
    state.set_turn_id("turn-1");
    assert_eq!(
        state.route_input(),
        InputRouting::Steer("turn-1".to_string())
    );
    // Empty turn id is unusable as expectedTurnId → queue.
    state.set_turn_id("");
    assert_eq!(state.route_input(), InputRouting::Queue);
}

#[test]
fn state_clear_turn_id_forces_queue_until_next_turn_started() {
    let mut state = CodexIoState::default();
    state.set_turn_active(true);
    state.set_turn_id("turn-1");
    assert_eq!(
        state.route_input(),
        InputRouting::Steer("turn-1".to_string())
    );
    // turn/completed clears the id; a still-active follow-on turn with no
    // observed id must queue rather than steer against a stale id.
    state.clear_turn_id();
    assert_eq!(state.current_turn_id(), None);
    assert_eq!(state.route_input(), InputRouting::Queue);
}

#[test]
fn checkpoint_reuse_and_duplicate_answers_cannot_authorize_another_request() {
    let mut state = CodexIoState::default();
    let request = || {
        ServerMessage::from_json_str(r#"{"id":"7","method":"item/commandExecution/requestApproval","params":{"threadId":"t","turnId":"u","itemId":"i","command":"test","cwd":"/tmp","kind":"humanCommand","startedAtMs":0}}"#).unwrap()
    };
    let mut first = request();
    state.bind_approval(&mut first);
    let old = state.pending_approval.as_ref().unwrap().0.clone();
    let mut second = request();
    state.bind_approval(&mut second);
    let key = state.pending_approval.as_ref().unwrap().0.clone();
    let legacy = PermissionDecision {
        allow: true,
        ..Default::default()
    };
    let human = PermissionDecision {
        human_decision: Some(shared::HumanDecision::Allow),
        ..legacy.clone()
    };
    assert!(state.take_approval(&old, &human).is_none());
    assert!(state.take_approval(&key, &legacy).is_none());
    let (native, response) = state.take_approval(&key, &human).unwrap();
    assert_eq!(native, codex_codes::RequestId::String("7".into()));
    assert_eq!(response["decision"], "accept");
    assert!(state.take_approval(&key, &human).is_none());
}

#[test]
fn state_steer_failure_then_turn_end_drains_queue_exactly_once() {
    // Reproduces the interleaving that was previously untestable: a turn is
    // active, a `turn/steer` attempt fails so the input is queued, then the
    // turn ends. The queued prompt must drain exactly once — and a second,
    // still-queued prompt waits for the *next* turn end.
    let mut state = CodexIoState::default();
    state.set_turn_active(true);
    state.set_turn_id("turn-1");

    // Two steer attempts fail and fall back to the queue.
    state.queue_prompt(queued_prompt("first"));
    state.queue_prompt(queued_prompt("second"));
    assert_eq!(state.queued_len(), 2);

    // First turn end drains exactly one (FIFO) and marks idle.
    let drained = state.on_turn_ended().expect("first prompt drains");
    assert_eq!(drained.0, "first");
    assert!(!state.turn_active());
    assert_eq!(state.queued_len(), 1);

    // The just-drained prompt starts a new turn; the second stays queued.
    state.set_turn_active(true);
    // A redundant turn-end (no new turn started meanwhile) must not
    // double-drain: it hands back the one remaining prompt, once.
    let drained = state.on_turn_ended().expect("second prompt drains");
    assert_eq!(drained.0, "second");
    assert_eq!(state.queued_len(), 0);

    // Nothing left to drain.
    state.set_turn_active(true);
    assert!(state.on_turn_ended().is_none());
    assert!(!state.turn_active());
}

#[test]
fn steer_params_sets_expected_turn_id_and_text() {
    let params = steer_params("thread-1", "turn-7", "hello mid-turn".to_string());
    assert_eq!(params.thread_id, "thread-1");
    // expected_turn_id is the race-safety anchor — must be carried through.
    assert_eq!(params.expected_turn_id, "turn-7");
    assert!(params.client_user_message_id.is_none());
    assert_eq!(params.input.len(), 1);
    match &params.input[0] {
        UserInput::Text { text, .. } => assert_eq!(text, "hello mid-turn"),
        other => panic!("expected text input, got {other:?}"),
    }
}

#[test]
fn a_configured_model_overrides_the_stored_thread_model_on_resume_and_fork() {
    let resume = codex_resume_params("thread-1".into(), Some("gpt-6.3-astra".into()));
    assert_eq!(resume.thread_id, "thread-1");
    assert_eq!(resume.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(resume.exclude_turns, Some(true));
    // No explicit model keeps whatever the thread was started with.
    assert_eq!(codex_resume_params("thread-1".into(), None).model, None);

    let config = SessionConfig {
        codex_fork_from_thread_id: Some("source".into()),
        ..SessionConfig::default()
    };
    let fork = codex_fork_params(&config, Some("gpt-6.3-astra".into())).expect("fork params");
    assert_eq!(fork.model.as_deref(), Some("gpt-6.3-astra"));
}
