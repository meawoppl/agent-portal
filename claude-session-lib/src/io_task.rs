//! Background task for Claude sessions.
//!
//! Owns the [`ClaudeAsyncClient`] exclusively, draining stdout into neutral
//! [`IoEvent::Classified`] decisions and translating [`IoCommand::UserInput`] /
//! [`IoCommand::Permission`] into claude's wire form on stdin. Also implements
//! the upstream-429 rate-limit
//! turn-retry state machine (see the `RATE_LIMIT_TEXT_PREFIX` comment
//! below).

mod usage_limits;
use usage_limits::*;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use chrono::{NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use claude_codes::io::{ContentBlock, ControlResponse, PermissionResult};
use claude_codes::{AsyncClient as ClaudeAsyncClient, ClaudeInput, ClaudeOutput};
use rand::Rng;
use session_lib::error::SessionError;
use session_lib::io::{IoCommand, IoEvent};
use session_lib::{
    AgentOutputClassifier, ClaudeAdapter, PermissionDecision, TurnOutcome, TurnTracker,
};
use shared::strings::truncate_with_ellipsis;
use shared::PortalMessage;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::strings::is_non_blank;

/// Build a Claude `ControlResponse` from a neutral [`PermissionDecision`].
///
/// Mirrors the allow/deny/remember mapping the generic `Session` used to do
/// inline; it now lives at the Claude edge since the I/O task owns the typed
/// client (#1165 item 2, phase A slice 2). `decision.remember` is opaque JSON
/// (serialized `claude_codes::Permission`s) — the Value-based allow handles it.
fn claude_control_response(request_id: &str, decision: PermissionDecision) -> ControlResponse {
    if decision.allow {
        let input_value = decision
            .modified_input
            .unwrap_or(serde_json::Value::Object(Default::default()));
        if decision.remember.is_empty() {
            ControlResponse::from_result(request_id, PermissionResult::allow(input_value))
        } else {
            ControlResponse::from_result(
                request_id,
                PermissionResult::allow_with_permissions(input_value, decision.remember),
            )
        }
    } else {
        let reason = decision.reason.unwrap_or_else(|| "User denied".to_string());
        ControlResponse::from_result(request_id, PermissionResult::deny(reason))
    }
}

fn reported_model_context_window(
    entries: Option<&std::collections::BTreeMap<String, claude_codes::io::ModelUsageEntry>>,
    model: Option<&str>,
) -> Option<i64> {
    let model = model?;
    let entries = entries?;
    entries
        .get(model)
        .or_else(|| {
            entries
                .iter()
                .find_map(|(name, entry)| name.eq_ignore_ascii_case(model).then_some(entry))
        })
        .and_then(|entry| {
            i64::try_from(entry.context_window)
                .ok()
                .filter(|window| *window > 0)
        })
}

#[derive(Debug)]
struct EchoDropMarker {
    expected_text: String,
}

struct ClaudeUserInputSend<'a> {
    client: &'a mut ClaudeAsyncClient,
    session_id: Uuid,
    text: String,
    delivered: Option<oneshot::Sender<session_lib::io::InputDeliveryResult>>,
    display_event: Option<Box<serde_json::Value>>,
    event_tx: &'a mpsc::UnboundedSender<IoEvent>,
    pending_echo_drops: &'a mut VecDeque<EchoDropMarker>,
    synthesize_visible_echo: bool,
}

async fn send_claude_user_input(
    args: ClaudeUserInputSend<'_>,
) -> Result<ClaudeInput, claude_codes::Error> {
    let ClaudeUserInputSend {
        client,
        session_id,
        text,
        delivered,
        display_event,
        event_tx,
        pending_echo_drops,
        synthesize_visible_echo,
    } = args;
    let automated = display_event
        .as_deref()
        .is_some_and(automated_display_input);
    let input = claude_user_input(text.clone(), session_id, automated);
    let result = client.send(&input).await;

    if result.is_ok() {
        pending_echo_drops.push_back(EchoDropMarker {
            expected_text: text.clone(),
        });
        if synthesize_visible_echo {
            if let Some(value) = synthetic_user_echo_value(&text, display_event, session_id) {
                let _ = event_tx.send(IoEvent::RawOutput(value));
            }
        }
    }

    if let Some(delivered) = delivered {
        let _ = delivered.send(
            result
                .as_ref()
                .map(|_| ())
                .map_err(|e| e.to_string().into()),
        );
    }

    result.map(|_| input)
}

/// Preserve normal output processing while the main receive loop waits for a
/// settings acknowledgement. A successful stdin write is not CLI acceptance.
async fn prepare_claude_user_input(
    args: ClaudeUserInputSend<'_>,
    effort: Option<shared::ReasoningEffort>,
    controller: &mut crate::effort::EffortController,
) -> Result<Option<ClaudeInput>, claude_codes::Error> {
    let ClaudeUserInputSend {
        client,
        session_id,
        text,
        delivered,
        display_event,
        event_tx,
        pending_echo_drops,
        synthesize_visible_echo,
    } = args;
    let prepared = controller.prepare(
        crate::effort::UserInput {
            text,
            delivered,
            display_event,
        },
        effort,
    );
    match prepared {
        Ok(crate::effort::PreparedInput::Direct(input)) => {
            send_claude_user_input(ClaudeUserInputSend {
                client,
                session_id,
                text: input.text,
                delivered: input.delivered,
                display_event: input.display_event,
                event_tx,
                pending_echo_drops,
                synthesize_visible_echo,
            })
            .await
            .map(Some)
        }
        Ok(crate::effort::PreparedInput::Configure(request)) => {
            if let Err(error) = client.send(&request).await {
                controller.cancel(&error.to_string());
                return Err(error);
            }
            Ok(None)
        }
        Err(reason) => {
            let _ = event_tx.send(IoEvent::RawOutput(PortalMessage::text(reason).to_json()));
            Ok(None)
        }
    }
}

#[derive(serde::Serialize)]
struct EffortCapableOutput<'a> {
    #[serde(flatten)]
    output: &'a ClaudeOutput,
    #[serde(flatten)]
    capability: shared::claude_effort::ClaudeEffortCapability,
}

fn effort_capable_output(output: &ClaudeOutput) -> serde_json::Value {
    let is_init = matches!(output, ClaudeOutput::System(system) if system.as_init().is_some());
    serde_json::to_value(EffortCapableOutput {
        output,
        capability: shared::claude_effort::ClaudeEffortCapability {
            portal_effort_control: is_init,
        },
    })
    .unwrap_or_default()
}

fn automated_display_input(value: &serde_json::Value) -> bool {
    if let Ok(portal) = serde_json::from_value::<shared::PortalMessage>(value.clone()) {
        if portal.message_type == shared::PortalMessage::MESSAGE_TYPE {
            return portal.automated || portal.agent_facing_text().is_some();
        }
    }
    matches!(serde_json::from_value::<ClaudeOutput>(value.clone()),
        Ok(ClaudeOutput::User(user)) if user.text_not_typed == Some(true))
}

fn claude_user_input(text: String, session_id: Uuid, automated: bool) -> ClaudeInput {
    let mut input = ClaudeInput::user_message(text, session_id);
    if let ClaudeInput::User(user) = &mut input {
        user.text_not_typed = automated.then_some(true);
    }
    input
}

pub(crate) fn automated_user_echo_value(text: String, session_id: Uuid) -> serde_json::Value {
    let ClaudeInput::User(user) = claude_user_input(text, session_id, true) else {
        return serde_json::Value::Null;
    };
    serde_json::to_value(ClaudeOutput::User(user)).unwrap_or_default()
}

pub(crate) fn claude_user_echo_value(text: String, session_id: Uuid) -> serde_json::Value {
    let input = claude_user_input(text, session_id, false);
    let ClaudeInput::User(user) = input else {
        return serde_json::Value::Null;
    };
    serde_json::to_value(ClaudeOutput::User(user)).unwrap_or_default()
}

fn synthetic_user_echo_value(
    text: &str,
    display_event: Option<Box<serde_json::Value>>,
    session_id: Uuid,
) -> Option<serde_json::Value> {
    if let Some(event) = display_event {
        return Some(*event);
    }
    if should_suppress_synthetic_user_echo(text) {
        return None;
    }
    Some(claude_user_echo_value(text.to_string(), session_id))
}

/// Build the interrupt to write to claude's stdin.
///
/// The CLI's control protocol requires the interrupt wrapped as a
/// `control_request` with a unique `request_id` — the same envelope as
/// `can_use_tool` / `initialize`. A bare `{"subtype":"interrupt"}` is silently
/// ignored. `claude-codes` 2.1.220 provides that envelope typed (SDK #218, which
/// this used to hand-build as raw JSON), so the constructor is now the whole
/// implementation.
fn interrupt_input() -> ClaudeInput {
    ClaudeInput::interrupt(format!("interrupt-{}", uuid::Uuid::new_v4()))
}

fn plain_input_text(input: &ClaudeInput) -> Option<String> {
    let ClaudeInput::User(user) = input else {
        return None;
    };
    let mut text = String::new();
    let mut saw_text = false;
    for block in &user.message.content {
        match block {
            ContentBlock::Text(t) => {
                saw_text = true;
                text.push_str(&t.text);
            }
            _ => return None,
        }
    }
    saw_text.then_some(text)
}

fn should_suppress_synthetic_user_echo(text: &str) -> bool {
    !is_non_blank(text) || is_system_reminder_text(text)
}

fn is_system_reminder_text(text: &str) -> bool {
    text.trim_start().starts_with("<system-reminder>")
}

fn plain_user_echo_text(output: &ClaudeOutput) -> Option<String> {
    let ClaudeOutput::User(user) = output else {
        return None;
    };
    if user.tool_use_result.is_some() {
        return None;
    }

    let mut saw_text = false;
    let mut text = String::new();
    for block in &user.message.content {
        match block {
            ContentBlock::Text(t) => {
                saw_text = true;
                text.push_str(&t.text);
            }
            // Tool results, images, and other structured user frames are real
            // agent output, not CLI echoes of stdin.
            _ => return None,
        }
    }

    saw_text.then_some(text)
}

// Detector for the upstream-429 turn shape. When Anthropic's API rate-limits a
// request, `claude --print` doesn't fail — it streams an assistant message
// whose first text block starts with this prefix, then emits a Result with
// is_error=true. We retry that turn for the user with full-jitter exponential
// backoff.
const RATE_LIMIT_TEXT_PREFIX: &str = "API Error: Server is temporarily limiting requests";

/// The model id the CLI stamps on messages it injects itself. Real usage never
/// rides these, so they must not anchor context occupancy — the CLI's own
/// predicate excludes them (`lIe`: `e.message.model !== jC`, where
/// `jC = "<synthetic>"`; verified in Claude Code 2.1.220). #1517.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// Texts the CLI treats as injected/synthetic assistant content, excluded from
/// the context anchor. These are the resolved members of the CLI's `_mt` set
/// (`lIe`, Claude Code 2.1.220): interrupt notices and tool-rejection notices.
/// Compared as prefixes because the longer two continue with instructions.
const SYNTHETIC_ASSISTANT_TEXTS: &[&str] = &[
    "[Request interrupted by user]",
    "[Request interrupted by user for tool use]",
    "No response requested.",
    "The user doesn't want to take this action right now.",
    "The user doesn't want to proceed with this tool use.",
];

/// Context tokens contributed by one assistant-message usage snapshot.
///
/// Matches the CLI's status-line form (`pro`, Claude Code 2.1.220):
/// `input + cache_creation + cache_read`, **excluding** `output_tokens`. (The
/// CLI's internal auto-compact accounting, `cIe`, does add output; the status
/// line — what a user sees as "% context used" — does not, and that is the
/// semantics this gauge reproduces.)
fn context_snapshot_tokens(usage: &claude_codes::io::AssistantUsage) -> i64 {
    usage.input_tokens as i64
        + usage.cache_creation_input_tokens as i64
        + usage.cache_read_input_tokens as i64
}

/// Extended-thinking share of the result's output tokens. Older Claude
/// versions omit the breakdown, so mixed deployments preserve the existing
/// zero fallback. Saturate the wire's `u64` at our metrics schema's `i64`.
fn result_thinking_tokens(usage: Option<&claude_codes::io::UsageInfo>) -> i64 {
    usage
        .and_then(|u| u.output_tokens_details.as_ref())
        .and_then(|details| details.thinking_tokens)
        .map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Whether an assistant frame may anchor context occupancy, mirroring the CLI's
/// `lIe`: it must carry usage, not be CLI-injected content, and not be stamped
/// with the synthetic model.
fn can_anchor_context(msg: &claude_codes::io::AssistantMessage) -> bool {
    if msg.message.model == SYNTHETIC_MODEL {
        return false;
    }
    // The CLI only inspects the FIRST content block, so a real reply that merely
    // quotes one of these strings later is unaffected.
    let first_text = msg.message.content.iter().find_map(|b| match b {
        ContentBlock::Text(t) => Some(t.text.as_str()),
        _ => None,
    });
    let first_is_text = matches!(msg.message.content.first(), Some(ContentBlock::Text(_)));
    if first_is_text {
        if let Some(text) = first_text {
            if SYNTHETIC_ASSISTANT_TEXTS
                .iter()
                .any(|synthetic| text.starts_with(synthetic))
            {
                return false;
            }
        }
    }
    true
}

fn should_drop_fresh_start_output(output: &ClaudeOutput) -> bool {
    match output {
        ClaudeOutput::Assistant(asst) => {
            assistant_has_pre_input_visible_or_actionable_content(asst)
        }
        ClaudeOutput::ControlRequest(_) | ClaudeOutput::ToolProgress(_) | ClaudeOutput::User(_) => {
            true
        }
        ClaudeOutput::System(_)
        | ClaudeOutput::RateLimitEvent(_)
        | ClaudeOutput::PromptSuggestion(_)
        | ClaudeOutput::ConversationReset(_)
        | ClaudeOutput::ControlResponse(_)
        | ClaudeOutput::Error(_)
        | ClaudeOutput::Result(_) => false,
        // New typed status/stream variants should not trip the fresh-start
        // guard by default. Known visible/actionable startup leaks are handled
        // explicitly above.
        _ => false,
    }
}

fn should_interrupt_fresh_start_output(output: &ClaudeOutput) -> bool {
    match output {
        ClaudeOutput::Assistant(asst) => assistant_has_pre_input_tool_use(asst),
        ClaudeOutput::ControlRequest(_) => true,
        _ => false,
    }
}

fn assistant_has_pre_input_visible_or_actionable_content(
    msg: &claude_codes::io::AssistantMessage,
) -> bool {
    msg.message.content.iter().any(|block| match block {
        ContentBlock::Text(text) => is_non_blank(&text.text),
        ContentBlock::ToolUse(_) | ContentBlock::ServerToolUse(_) | ContentBlock::McpToolUse(_) => {
            true
        }
        _ => false,
    })
}

fn assistant_has_pre_input_tool_use(msg: &claude_codes::io::AssistantMessage) -> bool {
    msg.message.content.iter().any(|block| {
        matches!(
            block,
            ContentBlock::ToolUse(_) | ContentBlock::ServerToolUse(_) | ContentBlock::McpToolUse(_)
        )
    })
}

fn is_reportable_model(model: &str) -> bool {
    !model.is_empty() && model != SYNTHETIC_MODEL
}
const MAX_RATE_LIMIT_RETRIES: u32 = 30;
const RATE_LIMIT_BACKOFF_CAP_SECS: u64 = 60;

/// Decision produced at a rate-limited turn's error terminator. The RNG-drawn
/// backoff delay is intentionally left to the caller (the state machine stays
/// deterministic); it only reports the backoff *window* to draw from.
#[derive(Debug)]
enum RateLimitDecision {
    /// No prior input to re-issue — do nothing.
    NoInput,
    /// Retry budget exhausted after `attempts` consecutive rate-limited turns;
    /// the caller surfaces the give-up notice. The counter has been reset.
    GiveUp { attempts: u32 },
    /// Re-issue `input` after a full-jitter backoff drawn from `[0, exp_cap]`
    /// seconds; `attempt`/`max` are for the user-facing retry notice.
    Retry {
        input: Box<ClaudeInput>,
        exp_cap: u64,
        attempt: u32,
        max: u32,
    },
}

/// Mutable driver state for a Claude session's I/O loop, gathered out of the
/// select-loop so the rate-limit retry machine and the stdin-echo-drop
/// bookkeeping have pure, unit-testable transition methods (issue #917). The
/// loop keeps only channel recv, effect execution, and claude-client I/O.
///
/// Deliberately excludes the metrics/token trackers (`TurnTracker`, the
/// subagent rollup, model/tier latches): those are already cohesive and their
/// updates are interleaved with client reads, so folding them in would not add
/// testability.
#[derive(Default)]
struct ClaudeIoState {
    /// The most recent user input we sent — kept so we can re-issue it on a
    /// rate-limited turn without bothering the user.
    last_input: Option<ClaudeInput>,
    /// Consecutive rate-limited turns. Reset on success, on fresh user input,
    /// and after a max-out give-up.
    rate_limit_attempts: u32,
    /// Set while an assistant frame in the current turn matched the rate-limit
    /// text prefix. Latched until the turn's Result frame so we can classify the
    /// whole turn on its terminator.
    current_turn_was_rate_limited: bool,
    /// Parsed `(reset_at_rfc3339, source_message)` when the current turn hit the
    /// weekly session limit; consumed on the error terminator.
    pending_session_limit: Option<(String, String)>,
    /// FIFO markers for CLI stdin echoes we expect to drop from the transcript
    /// (claude re-emits each user message we send it as a `user` frame).
    pending_echo_drops: VecDeque<EchoDropMarker>,
}

impl ClaudeIoState {
    fn set_last_input(&mut self, input: ClaudeInput) {
        self.last_input = Some(input);
    }

    fn current_turn_was_rate_limited(&self) -> bool {
        self.current_turn_was_rate_limited
    }

    fn has_pending_session_limit(&self) -> bool {
        self.pending_session_limit.is_some()
    }

    /// An assistant frame's first text block matched the upstream-429 prefix.
    fn note_rate_limited_turn(&mut self) {
        self.current_turn_was_rate_limited = true;
    }

    /// An assistant frame carried a parseable weekly-session-limit banner.
    fn note_session_limit(&mut self, reset_at: String, source_message: String) {
        self.pending_session_limit = Some((reset_at, source_message));
    }

    /// Clear the per-turn retry/limit latches. Shared by fresh user input, a
    /// successful (non-error) Result, and retry cancellation (a new command
    /// arriving mid-backoff) — all of which reset the same three fields.
    fn reset_turn_retry_state(&mut self) {
        self.rate_limit_attempts = 0;
        self.current_turn_was_rate_limited = false;
        self.pending_session_limit = None;
    }

    /// Consume the pending session-limit banner (emitted once on the error
    /// terminator).
    fn take_session_limit(&mut self) -> Option<(String, String)> {
        self.pending_session_limit.take()
    }

    /// Decide what to do at a rate-limited turn's error terminator. Only called
    /// when the turn's error Result was rate-limited; clears the per-turn
    /// rate-limit latch, then advances the retry budget.
    fn on_rate_limit_terminator(&mut self) -> RateLimitDecision {
        self.current_turn_was_rate_limited = false;
        let Some(mut input) = self.last_input.clone() else {
            return RateLimitDecision::NoInput;
        };
        if let ClaudeInput::User(user) = &mut input {
            user.text_not_typed = Some(true);
        }
        if self.rate_limit_attempts >= MAX_RATE_LIMIT_RETRIES {
            let attempts = self.rate_limit_attempts;
            self.rate_limit_attempts = 0;
            return RateLimitDecision::GiveUp { attempts };
        }
        self.rate_limit_attempts += 1;
        // Full-jitter exponential backoff:
        //   delay ∈ [0, min(cap, 2^attempt)] seconds.
        // attempt=1 -> [0,2]; 2 -> [0,4]; 3 -> [0,8]; 4 -> [0,16]; the cap
        // saturates by attempt 5 but we max-out before that.
        let exp_cap = 2u64
            .saturating_pow(self.rate_limit_attempts)
            .min(RATE_LIMIT_BACKOFF_CAP_SECS);
        RateLimitDecision::Retry {
            input: Box::new(input),
            exp_cap,
            attempt: self.rate_limit_attempts,
            max: MAX_RATE_LIMIT_RETRIES,
        }
    }

    /// Record that we sent `text` on stdin — claude will echo it back as a
    /// `user` frame we must drop from the transcript.
    fn push_echo_drop(&mut self, expected_text: String) {
        self.pending_echo_drops
            .push_back(EchoDropMarker { expected_text });
    }

    /// Whether an inbound `user` frame is a CLI echo of stdin we should drop.
    /// Consumes the matching pending marker (FIFO); unconditional drops
    /// (system-reminders, empty) don't consume a marker.
    fn should_drop_user_echo(&mut self, output: &ClaudeOutput) -> bool {
        let Some(echoed_text) = plain_user_echo_text(output) else {
            return false;
        };

        if is_system_reminder_text(&echoed_text) {
            tracing::debug!("Dropping system-reminder user echo from transcript");
            return true;
        }

        if !is_non_blank(&echoed_text) {
            tracing::debug!("Dropping empty user echo from transcript");
            return true;
        }

        if let Some(marker) = self.pending_echo_drops.pop_front() {
            if marker.expected_text != echoed_text {
                tracing::warn!(
                    "Dropping Claude user echo with mismatched text; expected={}, echoed={}",
                    truncate_with_ellipsis(&marker.expected_text, 120),
                    truncate_with_ellipsis(&echoed_text, 120)
                );
            }
            return true;
        }

        false
    }

    /// Drop any echo markers that never matched by the turn boundary — the CLI
    /// coalesced/omitted the echo, so a stale marker would wrongly swallow the
    /// next real user frame.
    fn clear_stale_echo_markers(&mut self) {
        let count = self.pending_echo_drops.len();
        if count == 0 {
            return;
        }
        self.pending_echo_drops.clear();
        tracing::warn!(
            "Cleared {} pending Claude user echo drop marker(s) at turn boundary",
            count
        );
    }
}

/// Background task that owns the Claude process and handles all I/O.
///
/// This task:
/// - Continuously reads stdout to prevent OS pipe buffer overflow.
/// - Processes commands from the command channel to send input to Claude.
///
/// By owning the client exclusively, we avoid deadlocks that would occur
/// if we tried to share it between tasks with a mutex.
pub(crate) async fn claude_io_task(
    session_id: Uuid,
    resume: bool,
    mut client: ClaudeAsyncClient,
    mut command_rx: mpsc::UnboundedReceiver<IoCommand>,
    event_tx: mpsc::UnboundedSender<IoEvent>,
) {
    // Take stderr so we can read it if Claude exits unexpectedly.
    let mut stderr_reader = client.take_stderr();

    // Rate-limit retry machine + stdin-echo-drop bookkeeping, gathered into a
    // state struct with pure transition methods (issue #917).
    let mut state = ClaudeIoState::default();

    // Per-turn performance metrics tracker. `start`ed on each user input,
    // `record_content_frame`d on assistant/text frames, finalized on
    // `ClaudeOutput::Result`. See `session_lib::turn_tracker`.
    let mut turn_tracker = TurnTracker::new(session_id);
    let mut cost_tracker = shared::claude_cost::ClaudeTurnCostTracker::default();
    let mut effort_controller = crate::effort::EffortController::default();
    // Model + service tier observed for the current turn. Picked up from
    // `ClaudeOutput::System(Init)` (issued at session start) and the
    // assistant message's `model` field (per-message); the tracker doesn't
    // know either on its own.
    let mut current_model: Option<String> = None;
    // Context-occupancy anchor (#1517): tokens from the LAST real assistant
    // usage, which is a per-API-call snapshot. Deliberately not the Result
    // frame's usage — that is an accumulated roll-up across the turn's
    // iterations (the CLI sums usage field-by-field in `vTo`), so its
    // cache_read re-counts nearly the whole context once per tool call and a
    // tool-heavy turn reads many times over the window.
    let mut context_anchor_tokens: Option<i64> = None;
    // Message id the anchor came from, so streamed chunks sharing an id don't
    // re-anchor: the CLI takes the first chunk of a group (`e1d` de-dupes on
    // `message.id`).
    let mut context_anchor_msg_id: Option<String> = None;
    let mut current_service_tier: Option<String> = None;
    // Session-lifetime subagent (`Task`) usage rollup (claude-codes 2.1.160,
    // #1275). Unlike the hand-rolled per-turn sum it replaces, the rollup
    // dedupes Task results by agentId — so frames replayed on resume can
    // never double-count. Per-turn attribution is total-at-finalize minus
    // total-at-turn-start; resume-replayed results that arrive BEFORE the
    // first turn starts land outside every turn window.
    let mut subagent_rollup = claude_codes::SubagentUsageRollup::default();
    let mut subagent_tokens_at_turn_start: i64 = 0;
    let mut saw_user_input = resume;

    loop {
        let effort_deadline = effort_controller.deadline();
        tokio::select! {
            _ = async {
                if let Some(deadline) = effort_deadline {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                } else { std::future::pending::<()>().await; }
            } => {
                let reason = "Claude did not acknowledge the effort change. The prompt was not sent; retry with Auto or restart the session.";
                if effort_controller.cancel(reason) {
                    let _ = event_tx.send(IoEvent::RawOutput(PortalMessage::text(reason.to_string()).to_json()));
                }
            }
            // Handle incoming commands (input to send to Claude).
            Some(cmd) = command_rx.recv() => {
                let result = match cmd {
                    IoCommand::UserInput {
                        text,
                        reasoning_effort,
                        delivered,
                        display_event,
                    } => {
                        // Each fresh user input gets its own retry budget.
                        state.reset_turn_retry_state();
                        let r = prepare_claude_user_input(ClaudeUserInputSend {
                            client: &mut client,
                            session_id,
                            text,
                            delivered,
                            display_event,
                            event_tx: &event_tx,
                            pending_echo_drops: &mut state.pending_echo_drops,
                            synthesize_visible_echo: true,
                        }, reasoning_effort, &mut effort_controller)
                        .await;
                        if let Ok(Some(input)) = &r {
                            saw_user_input = true;
                            subagent_tokens_at_turn_start = subagent_rollup.subagent_tokens as i64;
                            turn_tracker.start(Instant::now(), chrono::Utc::now());
                            state.set_last_input(input.clone());
                        }
                        r.map(|_| ())
                    }
                    IoCommand::Permission {
                        request_id,
                        decision,
                    } => {
                        let response = claude_control_response(&request_id, decision);
                        client.send_control_response(response).await
                    }
                    IoCommand::Interrupt => {
                        effort_controller.cancel("Input cancelled before its effort setting was acknowledged.");
                        // Cancel claude's in-flight turn. Sent as a wrapped
                        // `control_request` (see `interrupt_input`); a no-op on
                        // the CLI side when no turn is active.
                        client.send(&interrupt_input()).await.map(|_| ())
                    }
                    IoCommand::Shutdown { completed } => {
                        let _ = completed.send(());
                        break;
                    }
                };
                if let Err(e) = result {
                    let _ = event_tx.send(IoEvent::Error(SessionError::Agent(e.to_string())));
                }
            }

            // Read output from Claude.
            result = client.receive() => {
                match result {
                    Ok(output) => {
                        if let Some(acknowledgement) = effort_controller.acknowledge(&output) {
                            match acknowledgement {
                                Ok(input) => {
                                    saw_user_input = true;
                                    subagent_tokens_at_turn_start = subagent_rollup.subagent_tokens as i64;
                                    turn_tracker.start(Instant::now(), chrono::Utc::now());
                                    let sent = send_claude_user_input(ClaudeUserInputSend {
                                        client: &mut client, session_id, text: input.text,
                                        delivered: input.delivered, display_event: input.display_event,
                                        event_tx: &event_tx, pending_echo_drops: &mut state.pending_echo_drops,
                                        synthesize_visible_echo: true,
                                    }).await;
                                    match sent {
                                        Ok(input) => state.set_last_input(input),
                                        Err(error) => { let _ = event_tx.send(IoEvent::Error(SessionError::Agent(error.to_string()))); }
                                    }
                                }
                                Err(reason) => { let _ = event_tx.send(IoEvent::RawOutput(PortalMessage::text(reason).to_json())); }
                            }
                            continue;
                        }
                        if !saw_user_input && should_drop_fresh_start_output(&output) {
                            tracing::warn!(
                                "Dropping Claude output before first user input for fresh session {}: {}",
                                session_id,
                                output.message_type()
                            );
                            if should_interrupt_fresh_start_output(&output) {
                                if let Err(error) = client.send(&interrupt_input()).await {
                                    tracing::warn!(
                                        "Failed to interrupt Claude after pre-input output for fresh session {}: {}",
                                        session_id,
                                        error
                                    );
                                }
                            }
                            continue;
                        }

                        if state.should_drop_user_echo(&output) {
                            continue;
                        }

                        // Feed every frame to the subagent rollup (cheap
                        // no-op for non-Task-result frames; agentId-deduped).
                        subagent_rollup.observe(&output);
                        // Classify the frame before forwarding so we can
                        // decide whether the turn's terminator triggers an
                        // auto-retry, and feed the per-turn metrics tracker.
                        match &output {
                            ClaudeOutput::System(sys) => {
                                // Init frames carry the model name — latch
                                // it so we can stamp the turn metrics.
                                if let Some(init) = sys.as_init() {
                                    if init.model.is_some() {
                                        current_model = init.model.clone();
                                    }
                                }
                            }
                            ClaudeOutput::Assistant(asst) => {
                                // Any assistant frame counts as a content
                                // frame for TTFT / inter-token-gap purposes.
                                // The Result frame carries the *terminator*
                                // and is excluded from "content".
                                if turn_tracker.is_running() {
                                    turn_tracker.record_content_frame(Instant::now());
                                }
                                // Refresh per-turn model + service tier from
                                // the most recent assistant frame.
                                if is_reportable_model(&asst.message.model) {
                                    current_model = Some(asst.message.model.clone());
                                }
                                if let Some(usage) = &asst.message.usage {
                                    if let Some(tier) = &usage.service_tier {
                                        current_service_tier = Some(tier.clone());
                                    }
                                    // Re-anchor context occupancy on this frame
                                    // unless it repeats the current message id
                                    // (a streamed continuation) or is CLI-
                                    // injected content. Later groups overwrite
                                    // earlier ones, leaving the turn's last real
                                    // usage as the anchor.
                                    let id = asst.message.id.as_str();
                                    let same_group =
                                        context_anchor_msg_id.as_deref() == Some(id);
                                    if !same_group && can_anchor_context(asst) {
                                        context_anchor_msg_id = Some(id.to_string());
                                        context_anchor_tokens =
                                            Some(context_snapshot_tokens(usage));
                                    }
                                }
                                // Count tool-use blocks for the turn.
                                for block in &asst.message.content {
                                    if matches!(
                                        block,
                                        ContentBlock::ToolUse(_)
                                            | ContentBlock::ServerToolUse(_)
                                            | ContentBlock::McpToolUse(_)
                                    ) {
                                        turn_tracker.record_tool_call();
                                    }
                                }
                                if let Some((reset_at, source_message)) = assistant_usage_limit(asst) {
                                    state.note_session_limit(reset_at, source_message);
                                }
                                // Account limits wait for their exact reset; they
                                // must not enter the short upstream-429 retry loop.
                                if !matches!(asst.api_error.as_deref(), Some("usage_limit_reached" | "model_requires_usage_credits")) {
                                    for block in &asst.message.content {
                                        if let ContentBlock::Text(text) = block {
                                            if text.text.starts_with(RATE_LIMIT_TEXT_PREFIX) {
                                                state.note_rate_limited_turn();
                                            }
                                        }
                                    }
                                }
                            }
                            ClaudeOutput::Result(r) if !r.is_error => {
                                // Successful turn — clear consecutive-failure state.
                                state.reset_turn_retry_state();
                            }
                            _ => {}
                        }

                        // Finalize the per-turn metrics on the terminator.
                        // Done before the auto-retry branch so the metrics
                        // row reflects this turn, not the eventual retried
                        // turn (which will get its own row when `start` runs
                        // again).
                        if let ClaudeOutput::Result(ref r) = output {
                            state.clear_stale_echo_markers();
                            let usage = r.usage.as_ref();
                            let model = current_model.clone();
                            // `model_usage` is the CLI-resolved, provider-aware
                            // source of truth for the window that actually
                            // served this turn. Prefer it over the backend's
                            // model-name approximation: it captures native-1M
                            // capability, beta entitlement, and proxy-host
                            // environment resolution without duplicating the
                            // CLI's private capability table (#1529/#1533).
                            let model_context_window = reported_model_context_window(
                                r.model_usage.as_ref(),
                                model.as_deref(),
                            );
                            let outcome = TurnOutcome {
                                agent_type: shared::AgentType::Claude,
                                model,
                                service_tier: current_service_tier.clone().or_else(|| {
                                    usage
                                        .map(|u| u.service_tier.clone())
                                        .filter(|s| shared::strings::is_non_empty(s))
                                }),
                                input_tokens: usage
                                    .map(|u| u.input_tokens as i64)
                                    .unwrap_or(0),
                                output_tokens: usage
                                    .map(|u| u.output_tokens as i64)
                                    .unwrap_or(0),
                                cache_creation_tokens: usage
                                    .map(|u| u.cache_creation_input_tokens as i64)
                                    .unwrap_or(0),
                                cache_read_tokens: usage
                                    .map(|u| u.cache_read_input_tokens as i64)
                                    .unwrap_or(0),
                                thinking_tokens: result_thinking_tokens(usage),
                                // Per-request occupancy snapshot (#1517), not
                                // the roll-up in the token fields above.
                                context_snapshot_tokens: context_anchor_tokens,
                                // Subagent (`Task`) tokens attributed to THIS
                                // turn: the session-lifetime rollup's total
                                // minus its value when the turn started —
                                // the `<subagent_tokens>` line the CLI renders
                                // in its terminal `<usage>` (2.1.160, #1275).
                                subagent_tokens: (subagent_rollup.subagent_tokens as i64)
                                    .saturating_sub(subagent_tokens_at_turn_start),
                                stop_reason: r.stop_reason.clone(),
                                is_error: r.is_error,
                                total_cost_usd: cost_tracker.observe(r),
                                model_context_window,
                            };
                            if let Some(metrics) = turn_tracker.finalize(
                                Instant::now(),
                                chrono::Utc::now(),
                                outcome,
                            ) {
                                if metrics.has_known_model() {
                                    let _ = event_tx
                                        .send(IoEvent::TurnMetricsReady(Box::new(metrics)));
                                } else {
                                    tracing::warn!(
                                        "Claude result completed without model metadata for session {}; dropping turn metrics",
                                        session_id
                                    );
                                }
                            }
                        }

                        let terminator_is_error =
                            matches!(&output, ClaudeOutput::Result(r) if r.is_error);
                        let is_rate_limit_terminator =
                            terminator_is_error && state.current_turn_was_rate_limited()
                                && effort_controller.deadline().is_none();
                        let is_session_limit_terminator =
                            terminator_is_error && state.has_pending_session_limit();

                        // Classify the frame into neutral decisions here (the
                        // boundary that keeps `Session` free of `ClaudeOutput`)
                        // and forward each. `Session` buffers every `Visible`
                        // value before emitting it, preserving ordering.
                        let mut value = effort_capable_output(&output);
                        if is_rate_limit_terminator || is_session_limit_terminator {
                            if let Some(object) = value.as_object_mut() {
                                object.insert(shared::CLAUDE_RESULT_WILL_RETRY.into(), true.into());
                            }
                        }
                        let mut classifier = ClaudeAdapter;
                        let mut send_failed = false;
                        for decision in classifier.classify(value) {
                            if event_tx.send(IoEvent::Classified(decision)).is_err() {
                                // Receiver dropped, session ended.
                                send_failed = true;
                                break;
                            }
                        }
                        if send_failed {
                            break;
                        }

                        if is_session_limit_terminator {
                            if let Some((reset_at, source_message)) = state.take_session_limit() {
                                let _ = event_tx.send(IoEvent::SessionLimitReached {
                                    session_id,
                                    reset_at,
                                    source_message,
                                    prompt: USAGE_LIMIT_CONTINUE_PROMPT.to_string(),
                                });
                            }
                        }

                        if !is_rate_limit_terminator {
                            continue;
                        }

                        // Advance the retry machine on the rate-limited error
                        // terminator; the loop executes the resulting effect.
                        let (input, delay_secs, attempt, max) = match state
                            .on_rate_limit_terminator()
                        {
                            RateLimitDecision::NoInput => continue,
                            RateLimitDecision::GiveUp { attempts } => {
                                let _ = event_tx.send(IoEvent::RawOutput(
                                    PortalMessage::text(format!(
                                        "Rate-limited by upstream API {} times in a row \u{2014} not retrying. Send your message again to try once more.",
                                        attempts
                                    ))
                                    .to_json(),
                                ));
                                continue;
                            }
                            RateLimitDecision::Retry {
                                input,
                                exp_cap,
                                attempt,
                                max,
                            } => {
                                let delay_secs = {
                                    let mut rng = rand::thread_rng();
                                    rng.gen_range(0.0..=exp_cap as f64)
                                };
                                (input, delay_secs, attempt, max)
                            }
                        };
                        let _ = event_tx.send(IoEvent::RawOutput(
                            PortalMessage::text(format!(
                                "Rate-limited by upstream API. Retrying in {:.1}s (attempt {}/{}).",
                                delay_secs, attempt, max
                            ))
                            .to_json(),
                        ));

                        // Wait for the backoff window, but let a new user
                        // input cancel the retry and run normally.
                        let sleep = tokio::time::sleep(Duration::from_secs_f64(delay_secs));
                        tokio::pin!(sleep);
                        tokio::select! {
                            _ = &mut sleep => {
                                // Auto-retry of the same user input — fresh
                                // turn from a metrics standpoint, but tag
                                // the new turn with a stream-restart count
                                // so the dashboard can spot retried turns.
                                subagent_tokens_at_turn_start = subagent_rollup.subagent_tokens as i64;
                                turn_tracker.start(Instant::now(), chrono::Utc::now());
                                turn_tracker.record_stream_restart();
                                if let Err(e) = client.send(&input).await {
                                    let _ = event_tx.send(IoEvent::Error(
                                        SessionError::Agent(e.to_string()),
                                    ));
                                } else if let Some(expected_text) = plain_input_text(&input) {
                                    state.push_echo_drop(expected_text);
                                }
                            }
                            Some(cmd) = command_rx.recv() => {
                                match cmd {
                                    IoCommand::UserInput {
                                        text,
                                        reasoning_effort,
                                        delivered,
                                        display_event,
                                    } => {
                                        // User typed something while we were waiting
                                        // — honor that, abandon the retry, and reset
                                        // the budget for the new prompt. (The
                                        // rate-limit latch was already cleared by
                                        // `on_rate_limit_terminator`.)
                                        state.reset_turn_retry_state();
                                        let r = prepare_claude_user_input(ClaudeUserInputSend {
                                            client: &mut client,
                                            session_id,
                                            text,
                                            delivered,
                                            display_event,
                                            event_tx: &event_tx,
                                            pending_echo_drops: &mut state.pending_echo_drops,
                                            synthesize_visible_echo: true,
                                        }, reasoning_effort, &mut effort_controller)
                                        .await;
                                        match r {
                                            Ok(Some(new_input)) => {
                                                subagent_tokens_at_turn_start = subagent_rollup.subagent_tokens as i64;
                                                turn_tracker.start(Instant::now(), chrono::Utc::now());
                                                state.set_last_input(new_input);
                                            }
                                            Ok(None) => {}
                                            Err(e) => {
                                                let _ = event_tx.send(IoEvent::Error(
                                                    SessionError::Agent(e.to_string()),
                                                ));
                                            }
                                        }
                                    }
                                    IoCommand::Permission {
                                        request_id,
                                        decision,
                                    } => {
                                        let response =
                                            claude_control_response(&request_id, decision);
                                        if let Err(e) =
                                            client.send_control_response(response).await
                                        {
                                            let _ = event_tx.send(IoEvent::Error(
                                                SessionError::Agent(e.to_string()),
                                            ));
                                        }
                                    }
                                    IoCommand::Interrupt => {
                                        // Interrupt while waiting to retry a
                                        // rate-limited turn: abandon the retry
                                        // and cancel (a no-op on the CLI if the
                                        // turn isn't running).
                                        state.reset_turn_retry_state();
                                        if let Err(e) =
                                            client.send(&interrupt_input()).await
                                        {
                                            let _ = event_tx.send(IoEvent::Error(
                                                SessionError::Agent(e.to_string()),
                                            ));
                                        }
                                    }
                                    IoCommand::Shutdown { completed } => {
                                        let _ = completed.send(());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        // Deserialization errors are non-fatal: the CLI sent a message
                        // we don't understand yet. Wrap in a portal message so the
                        // frontend renders it cleanly, and keep the session alive.
                        if let claude_codes::Error::Deserialization(ref parse_err) = e {
                            tracing::warn!(
                                "Unparsable message from CLI (session continues): {}",
                                parse_err.error_message
                            );

                            let raw_display = parse_err
                                .raw_json
                                .as_ref()
                                .and_then(|v| serde_json::to_string_pretty(v).ok())
                                .unwrap_or_else(|| parse_err.error_message.clone());

                            let portal_json = PortalMessage::text(format!(
                                "Received an unrecognized message from the agent CLI. \
                                The session will continue normally.\n\n\
                                {}\n\n\
                                If you believe this is a bug, please report it at:\n\
                                https://github.com/meawoppl/rust-code-agent-sdks/issues",
                                raw_display
                            ))
                            .to_json();
                            let _ = event_tx.send(IoEvent::RawOutput(portal_json));
                            continue;
                        }

                        let err_str = e.to_string();
                        if err_str.contains("exit") || err_str.contains("terminated") {
                            let _ = event_tx.send(IoEvent::Exited { code: 1 });
                            break;
                        }
                        // Connection closed is fatal.
                        if matches!(e, claude_codes::Error::ConnectionClosed) {
                            let _ = event_tx.send(IoEvent::Exited { code: 1 });
                            break;
                        }
                        // Try to read stderr for more context.
                        let stderr_output = read_stderr(&mut stderr_reader).await;
                        let enriched_error = if let Some(stderr) = stderr_output {
                            SessionError::CommunicationError(format!(
                                "{}\nClaude stderr: {}",
                                e, stderr
                            ))
                        } else {
                            SessionError::Agent(e.to_string())
                        };
                        if event_tx.send(IoEvent::Error(enriched_error)).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Read available stderr output from the Claude process.
async fn read_stderr(
    stderr_reader: &mut Option<tokio::io::BufReader<tokio::process::ChildStderr>>,
) -> Option<String> {
    use tokio::io::AsyncReadExt;

    let reader = stderr_reader.as_mut()?;
    let mut buf = Vec::with_capacity(4096);

    // Use a short timeout — stderr may have data already buffered.
    match tokio::time::timeout(
        std::time::Duration::from_millis(500),
        reader.read_to_end(&mut buf),
    )
    .await
    {
        Ok(Ok(_)) if !buf.is_empty() => {
            let text = String::from_utf8_lossy(&buf).trim().to_string();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
