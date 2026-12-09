//! Background task for Claude sessions.
//!
//! Owns the [`ClaudeAsyncClient`] exclusively, draining stdout into neutral
//! [`IoEvent::Classified`] decisions and translating [`IoCommand::UserInput`] /
//! [`IoCommand::Permission`] into claude's wire form on stdin. Also implements
//! the upstream-429 rate-limit
//! turn-retry state machine (see the `RATE_LIMIT_TEXT_PREFIX` comment
//! below).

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

const USAGE_LIMIT_PREFIX: &str = "You've hit your ";
const OUT_OF_USAGE_CREDITS_PREFIX: &str = "You're out of usage credits";
const USAGE_LIMIT_CONTINUE_PROMPT: &str =
    "Continue from where you stopped before the Claude usage limit was reached.";

// Labels emitted by Claude's current quota formatter. Keep this explicit so
// normal assistant prose that happens to contain a reset time cannot schedule
// an automatic continuation.
const USAGE_LIMIT_LABELS: &[&str] = &[
    "session limit",
    "weekly limit",
    "Opus limit",
    "Sonnet limit",
    "Fable 5 limit",
    "usage credit limit",
    "usage limit",
    "limit",
    "individual spend limit",
    "individual usage limit",
    "org's monthly spend limit",
    "monthly spend limit",
    "org's monthly usage limit",
];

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

/// Typed account-limit timestamps are authoritative, including dates beyond
/// tomorrow. The text parser exists only for transcripts from older CLIs.
fn assistant_usage_limit(asst: &claude_codes::io::AssistantMessage) -> Option<(String, String)> {
    if asst.parent_tool_use_id.is_some() || asst.agent_id.is_some() {
        return None;
    }
    let texts: Vec<_> = asst
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    if matches!(
        asst.api_error.as_deref(),
        Some("usage_limit_reached" | "model_requires_usage_credits")
    ) {
        let epoch = asst
            .api_error_params
            .as_ref()
            .and_then(|params| params.rate_limit_info.as_ref())
            .and_then(|info| info.resets_at)
            .and_then(|seconds| i64::try_from(seconds).ok());
        if let Some(reset) = epoch.and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        {
            let source = if texts.is_empty() {
                "Claude usage limit reached".to_string()
            } else {
                texts.join("\n")
            };
            return Some((reset.to_rfc3339(), source));
        }
    } else if asst.api_error.is_some() {
        // Do not mistake a quoted legacy banner in another typed error for
        // an account limit.
        return None;
    }
    texts
        .into_iter()
        .find_map(|text| parse_usage_limit_reset(text).map(|reset| (reset, text.to_string())))
}

fn parse_usage_limit_reset(text: &str) -> Option<String> {
    let text = text.trim();
    if !is_usage_limit_pause(text) {
        return None;
    }

    let after_resets = text.split("resets ").nth(1)?;
    let open = after_resets.find('(')?;
    let close = after_resets[open + 1..].find(')')? + open + 1;
    let time_text = after_resets[..open].trim();
    let tz_text = after_resets[open + 1..close].trim();

    let tz: Tz = tz_text.parse().ok()?;
    let reset_time = parse_limit_time(time_text)?;
    let now_utc = Utc::now();
    let now_local = now_utc.with_timezone(&tz);
    let mut date = now_local.date_naive();

    let local_dt = match tz.from_local_datetime(&date.and_time(reset_time)) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(earlier, _) => earlier,
        chrono::LocalResult::None => {
            date = date.succ_opt()?;
            match tz.from_local_datetime(&date.and_time(reset_time)) {
                chrono::LocalResult::Single(dt) => dt,
                chrono::LocalResult::Ambiguous(earlier, _) => earlier,
                chrono::LocalResult::None => return None,
            }
        }
    };

    let reset_utc = if local_dt.with_timezone(&Utc) <= now_utc {
        let next_date = date.succ_opt()?;
        match tz.from_local_datetime(&next_date.and_time(reset_time)) {
            chrono::LocalResult::Single(dt) => dt,
            chrono::LocalResult::Ambiguous(earlier, _) => earlier,
            chrono::LocalResult::None => return None,
        }
    } else {
        local_dt
    };

    Some(reset_utc.with_timezone(&Utc).to_rfc3339())
}

fn is_usage_limit_pause(text: &str) -> bool {
    if text.starts_with(OUT_OF_USAGE_CREDITS_PREFIX) {
        return true;
    }
    let Some(rest) = text.strip_prefix(USAGE_LIMIT_PREFIX) else {
        return false;
    };
    let label = rest.split(" ·").next().unwrap_or(rest).trim();
    USAGE_LIMIT_LABELS.contains(&label)
}

fn parse_limit_time(input: &str) -> Option<NaiveTime> {
    let lower = input.trim().to_ascii_lowercase();
    for fmt in ["%-I:%M%P", "%-I:%M %P"] {
        if let Ok(time) = NaiveTime::parse_from_str(&lower, fmt) {
            return Some(time);
        }
    }

    // Chrono's 12-hour parser requires a minute component even when the
    // format omits it. Claude also emits compact hour-only values such as
    // `5pm`, so normalize those explicitly instead of relying on `%-I%P`.
    let compact = lower.replace(' ', "");
    let (hour_text, is_pm) = compact
        .strip_suffix("am")
        .map(|hour| (hour, false))
        .or_else(|| compact.strip_suffix("pm").map(|hour| (hour, true)))?;
    if hour_text.contains(':') {
        return None;
    }
    let hour_12 = hour_text.parse::<u32>().ok()?;
    if !(1..=12).contains(&hour_12) {
        return None;
    }
    let hour_24 = match (hour_12, is_pm) {
        (12, false) => 0,
        (12, true) => 12,
        (hour, false) => hour,
        (hour, true) => hour + 12,
    };
    NaiveTime::from_hms_opt(hour_24, 0, 0)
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
mod tests {
    use super::*;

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
            &shared::PortalMessage::agent_message(
                "codex".into(),
                session_id.to_string(),
                text.into()
            )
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
        frame["api_error_params"] = serde_json::from_str(
            r#"{"rate_limit_info":{"status":"rejected","resetsAt":1893456000}}"#,
        )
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
        assert!(parse_usage_limit_reset(
            "You've hit your patience · resets 5pm (America/Los_Angeles)"
        )
        .is_none());
    }

    #[test]
    fn parse_usage_limit_reset_returns_none_without_resets_clause() {
        // Has the limit banner but no parseable "resets … (TZ)" clause.
        assert!(
            parse_usage_limit_reset("You've hit your session limit. Try again later.").is_none()
        );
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
}
