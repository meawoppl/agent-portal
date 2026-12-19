use super::*;

pub(super) async fn start_codex_turn(
    client: &mut CodexAsyncClient,
    thread_id: &str,
    prompt: String,
    display_event: Option<Box<serde_json::Value>>,
    reasoning_effort: Option<shared::ReasoningEffort>,
    delivered: Option<DeliveryAck>,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) -> bool {
    // Codex's app-server protocol doesn't echo user input, so synthesize the
    // transcript entry before dispatching the turn. The agent always receives
    // `prompt` (the agent-facing text); only the *display* differs.
    emit_user_input_display(&prompt, display_event, event_tx);
    start_codex_turn_request(
        client,
        thread_id,
        prompt,
        reasoning_effort,
        delivered,
        event_tx,
    )
    .await
}

/// Emit the transcript display for a user input — the synthetic echo (plain
/// input) or the inter-agent provenance card (`display_event`). Codex's
/// app-server never echoes user input, so without this the frontend's
/// optimistic-send pending entry would never clear. `<system-reminder>`
/// wrappers (portal reminder injection) are suppressed so they don't render.
///
/// Shared by the fresh-turn (`start_codex_turn`) and mid-turn steer paths so
/// steered input renders identically to a queued/fresh prompt.
pub(super) fn emit_user_input_display(
    prompt: &str,
    display_event: Option<Box<serde_json::Value>>,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) {
    // Order matters: an explicit display event wins over the reminder-prefix
    // suppression below. The session-start reminder rides along on the FIRST
    // user input (see claude-session-lib's `fold_session_start_reminder`), so
    // that prompt both starts with `<system-reminder>` and carries the user's
    // own words as its display event — suppressing it here would delete the
    // user's message from the transcript.
    if display_event.is_none() && prompt.starts_with("<system-reminder>") {
        return;
    }
    match display_event {
        // Inter-agent message: emit the typed PortalContent::AgentMessage event
        // verbatim so it renders as the provenance card (matching the claude
        // echo-replacement path), not a raw "You" bubble.
        Some(event) => {
            let _ = event_tx.send(IoEvent::RawOutput(*event));
        }
        // Plain user input: synthesize a user echo in a shape that matches
        // ClaudeOutput::User parse + the frontend's content-based pending-match.
        None => {
            let echo = UserEchoEvent::new(prompt.to_string());
            let _ = event_tx.send(IoEvent::RawOutput(to_raw_output(&echo)));
        }
    }
}

/// Deliver `text` into the ACTIVE turn via `turn/steer`. The steered input
/// joins the turn's pending-input queue and is incorporated at the next
/// model-request boundary within the same turn — no new turn is started.
///
/// `expected_turn_id` must be the currently-running turn id: the app-server
/// requires it (non-empty) and rejects a mismatch (`ExpectedTurnMismatch`) for
/// race safety. Any error — typed steer failure (NoActiveTurn /
/// ExpectedTurnMismatch / ActiveTurnNotSteerable / EmptyInput) or transport
/// failure — is returned so the caller can fall back to queueing.
///
/// codex-codes 0.143.4 ships typed `TurnSteerParams` / `TurnSteerResponse` and
/// the `turn/steer` method constant, but no dedicated `AsyncClient::turn_steer`
/// wrapper, so we go through the public typed `request` escape hatch. This is
/// fully typed on both ends (no JSON-poking); swap in a wrapper if the SDK adds
/// one.
pub(super) async fn steer_codex_turn(
    client: &mut CodexAsyncClient,
    thread_id: &str,
    expected_turn_id: &str,
    text: String,
) -> codex_codes::Result<codex_codes::TurnSteerResponse> {
    let params = steer_params(thread_id, expected_turn_id, text);
    client
        .request(codex_codes::protocol::methods::TURN_STEER, &params)
        .await
}

pub(super) fn steer_params(
    thread_id: &str,
    expected_turn_id: &str,
    text: String,
) -> TurnSteerParams {
    TurnSteerParams {
        input: vec![UserInput::Text {
            text,
            text_elements: None,
        }],
        thread_id: thread_id.to_string(),
        expected_turn_id: expected_turn_id.to_string(),
        client_user_message_id: None,
    }
}

pub(super) async fn start_codex_turn_request(
    client: &mut CodexAsyncClient,
    thread_id: &str,
    prompt: String,
    reasoning_effort: Option<shared::ReasoningEffort>,
    delivered: Option<DeliveryAck>,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) -> bool {
    tracing::info!("Starting Codex turn with {} chars", prompt.len());

    let turn_params = turn_start_params(thread_id, prompt, reasoning_effort);
    match client.turn_start(&turn_params).await {
        Ok(_) => {
            if let Some(delivered) = delivered {
                let _ = delivered.send(Ok(()));
            }
            true
        }
        Err(e) => {
            let message = crate::cost::request_error(&e);
            let event = TurnFailedEvent::new(message.clone());
            let _ = event_tx.send(IoEvent::RawOutput(to_raw_output(&event)));
            if let Some(delivered) = delivered {
                let _ = delivered.send(Err(message.into()));
            }
            false
        }
    }
}

pub(super) fn codex_reasoning_effort(
    effort: shared::ReasoningEffort,
) -> codex_codes::ReasoningEffort {
    codex_codes::ReasoningEffort(effort.as_str().to_string())
}

pub(super) fn turn_start_params(
    thread_id: &str,
    prompt: String,
    reasoning_effort: Option<shared::ReasoningEffort>,
) -> TurnStartParams {
    TurnStartParams {
        input: vec![UserInput::Text {
            text: prompt,
            text_elements: None,
        }],
        thread_id: thread_id.to_string(),
        effort: reasoning_effort.map(codex_reasoning_effort),
        ..TurnStartParams::default()
    }
}
