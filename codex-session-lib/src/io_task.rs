//! Background task for Codex sessions using the app-server JSON-RPC protocol.
//!
//! Spawns a persistent `codex app-server --listen stdio://` process and
//! manages multi-turn conversations via thread/turn lifecycle. Converts
//! JSON-RPC notifications into exec-format JSONL events for the frontend.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::Instant;

use codex_codes::{
    AppServerBuilder, ApplyPatchApprovalResponse, AsyncClient as CodexAsyncClient,
    CommandExecutionRequestApprovalResponse, ExecCommandApprovalResponse, ServerMessage,
    ServerRequest, ThreadForkParams, ThreadResumeParams, ThreadStartParams, TurnInterruptParams,
    TurnStartParams, TurnSteerParams, UserInput,
};
use session_lib::error::SessionError;
use session_lib::io::{IoCommand, IoEvent};
use session_lib::snapshot::SessionConfig;
use session_lib::{PermissionDecision, TurnOutcome, TurnTracker};
use tokio::sync::{mpsc, oneshot};

use crate::events::{
    to_raw_output, CodexUsageEvent, ThreadStartedEvent, TurnFailedEvent, UserEchoEvent,
};
use crate::handler::handle_codex_server_message;
use crate::helpers::format_request_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexApprovalResponseKind {
    HumanCommand,
    AcceptDecline,
    ExecApprovedDenied,
    ApplyPatchApprovedDenied,
}

fn codex_fork_params(config: &SessionConfig) -> Option<ThreadForkParams> {
    if config.resume {
        return None;
    }
    Some(ThreadForkParams {
        thread_id: config.codex_fork_from_thread_id.clone()?,
        last_turn_id: config.codex_fork_last_turn_id.clone(),
        // A fork commonly launches in a newly-created git worktree. Unlike a
        // resume, it must not inherit the source thread's checkout.
        cwd: Some(config.working_directory.to_string_lossy().into_owned()),
        // Skip echoing the copied history back in the response: we only read
        // `thread.id` and `model` from it (the portal transcript rehydrates
        // from the backend's own replay path), and codex 0.153.x deprecates
        // full-history hydration for paginated threads. The fork still
        // carries its history server-side; this only trims the response.
        exclude_turns: Some(true),
        ..ThreadForkParams::default()
    })
}

/// The rejection message Codex 0.143.5+ requires on a `denied` approval
/// response — the user's deny comment when they left one, else a neutral
/// default so the wire frame is never empty.
fn rejection_text(decision: &PermissionDecision) -> String {
    decision
        .reason
        .clone()
        .unwrap_or_else(|| "Denied by user".to_string())
}

/// Map a neutral [`PermissionDecision`] to Codex's approval response. Codex's
/// v2 command/file-change requests use `accept` / `decline`; older v1
/// exec/apply-patch requests use `approved` / `denied`.
fn codex_approval_result(
    decision: &PermissionDecision,
    kind: CodexApprovalResponseKind,
) -> serde_json::Value {
    let result = match kind {
        CodexApprovalResponseKind::HumanCommand => {
            serde_json::to_value(match decision.human_decision {
                Some(shared::HumanDecision::Allow)
                    if decision.allow
                        && decision.remember.is_empty()
                        && decision.modified_input.is_none() =>
                {
                    CommandExecutionRequestApprovalResponse::accept()
                }
                Some(shared::HumanDecision::Deny) => {
                    CommandExecutionRequestApprovalResponse::decline()
                }
                _ => CommandExecutionRequestApprovalResponse::cancel(),
            })
        }
        CodexApprovalResponseKind::AcceptDecline if decision.allow => {
            serde_json::to_value(CommandExecutionRequestApprovalResponse::accept())
        }
        CodexApprovalResponseKind::AcceptDecline => {
            serde_json::to_value(CommandExecutionRequestApprovalResponse::decline())
        }
        CodexApprovalResponseKind::ExecApprovedDenied if decision.allow => {
            serde_json::to_value(ExecCommandApprovalResponse::approved())
        }
        CodexApprovalResponseKind::ExecApprovedDenied => serde_json::to_value(
            ExecCommandApprovalResponse::denied(rejection_text(decision)),
        ),
        CodexApprovalResponseKind::ApplyPatchApprovedDenied if decision.allow => {
            serde_json::to_value(ApplyPatchApprovalResponse::approved())
        }
        CodexApprovalResponseKind::ApplyPatchApprovedDenied => {
            serde_json::to_value(ApplyPatchApprovalResponse::denied(rejection_text(decision)))
        }
    };
    result.unwrap_or(serde_json::Value::Null)
}

type DeliveryAck = oneshot::Sender<session_lib::io::InputDeliveryResult>;
/// Queued user prompt: (agent-facing prompt text, delivery ack, optional typed
/// display event). The display event — when present — is an inter-agent
/// `PortalContent::AgentMessage` envelope the synthetic echo emits verbatim so
/// it renders as the provenance card instead of a raw user bubble (#inter-agent).
type QueuedPrompt = (
    String,
    Option<DeliveryAck>,
    Option<Box<serde_json::Value>>,
    Option<shared::ReasoningEffort>,
);

/// How a fresh `IoCommand::UserInput` should be delivered, given the current
/// turn state. Pure decision so the routing can be unit-tested without a live
/// app-server (there is no mock client harness in this crate).
#[derive(Debug, Clone, PartialEq, Eq)]
enum InputRouting {
    /// No turn is running — begin a new `turn/start`.
    StartTurn,
    /// A turn is running and its id is known — steer the input into it
    /// (`turn/steer`) so it lands mid-turn, matching claude's native stdin
    /// steering. Carries the id so the consumer never re-derives it.
    /// Falls back to `Queue` if the steer request itself fails.
    Steer(String),
    /// A turn is running but we haven't observed its `turn/started` yet, so we
    /// have no `expectedTurnId` (required, non-empty) to steer against — queue
    /// the input for the turn-end drain, exactly as before.
    Queue,
}

/// Decide how to deliver a user input. `turn/steer` requires a non-empty
/// `expectedTurnId` for race safety, so steering is only possible once we've
/// captured the active turn id from its `turn/started` notification.
fn route_user_input(turn_active: bool, current_turn_id: Option<&str>) -> InputRouting {
    match (turn_active, current_turn_id) {
        (false, _) => InputRouting::StartTurn,
        (true, Some(turn_id)) if !turn_id.is_empty() => InputRouting::Steer(turn_id.to_string()),
        (true, _) => InputRouting::Queue,
    }
}

/// Mutable driver state for a Codex session's I/O loop, gathered out of the
/// select-loop so the turn / queue / approval bookkeeping has pure,
/// unit-testable transition methods (issue #917). The loop keeps only channel
/// recv, effect execution, and app-server I/O; every decision about *whether a
/// turn is active*, *how to route a fresh input*, *which approval-response
/// shape a request expects*, and *what to drain at turn end* lives here.
///
/// Deliberately excludes the metrics/token trackers (`TurnTracker`,
/// `CodexSubagentTokenTracker`, the usage latches): those are already cohesive
/// structs and their updates are interleaved with app-server reads, so folding
/// them in would not add testability.
#[derive(Default)]
struct CodexIoState {
    /// Whether a turn is currently being driven (a `turn/start` has been
    /// dispatched and its `turn/completed` not yet observed).
    turn_active: bool,
    /// The active turn's id, captured from `turn/started`; required (non-empty)
    /// to steer or interrupt. `None` until observed; cleared on `turn/completed`.
    current_turn_id: Option<String>,
    /// User prompts that arrived while a turn was active but un-steerable;
    /// drained one-per-turn-end in FIFO order.
    queued_prompts: VecDeque<QueuedPrompt>,
    /// Per-request approval-response shape, latched when the server→client
    /// approval request arrives and consumed when the user's decision returns.
    pending_approval: Option<(String, codex_codes::RequestId, CodexApprovalResponseKind)>,
}

impl CodexIoState {
    fn turn_active(&self) -> bool {
        self.turn_active
    }

    fn set_turn_active(&mut self, active: bool) {
        self.turn_active = active;
    }

    fn current_turn_id(&self) -> Option<&str> {
        self.current_turn_id.as_deref()
    }

    /// Latch the active turn id from any notification that names a turn
    /// (`turn/started` and every later turn-scoped frame).
    fn set_turn_id(&mut self, turn_id: &str) {
        self.current_turn_id = Some(turn_id.to_string());
    }

    /// Clear the active turn id at `turn/completed`.
    fn clear_turn_id(&mut self) {
        self.current_turn_id = None;
    }

    /// Decide how to deliver a fresh user input given the current turn state.
    fn route_input(&self) -> InputRouting {
        route_user_input(self.turn_active, self.current_turn_id.as_deref())
    }

    /// Queue a prompt for the next turn-end drain (a turn is active but
    /// un-steerable, or a `turn/steer` attempt failed).
    fn queue_prompt(&mut self, prompt: QueuedPrompt) {
        self.queued_prompts.push_back(prompt);
    }

    /// Count of prompts currently queued (for log messages).
    fn queued_len(&self) -> usize {
        self.queued_prompts.len()
    }

    /// A turn ended: mark idle and hand back the next queued prompt to start,
    /// if any. Pops at most one — the remainder wait for the next turn end,
    /// exactly as the pre-extraction loop did.
    fn on_turn_ended(&mut self) -> Option<QueuedPrompt> {
        self.turn_active = false;
        self.queued_prompts.pop_front()
    }

    /// Keep the original typed JSON-RPC id inside this app-server generation.
    /// A new checkpoint gets a fresh opaque id even if Codex reuses its id.
    fn bind_approval(&mut self, msg: &mut ServerMessage) {
        let Some((_, kind)) = approval_response_kind(msg) else {
            return;
        };
        let ServerMessage::Request { id, .. } = msg else {
            return;
        };
        let key = uuid::Uuid::new_v4().to_string();
        self.pending_approval = Some((key.clone(), id.clone(), kind));
        *id = codex_codes::RequestId::String(key);
    }

    fn take_approval(
        &mut self,
        key: &str,
        decision: &PermissionDecision,
    ) -> Option<(codex_codes::RequestId, serde_json::Value)> {
        let (pending, _, kind) = self.pending_approval.as_ref()?;
        if pending != key
            || (*kind == CodexApprovalResponseKind::HumanCommand)
                != decision.human_decision.is_some()
        {
            return None;
        }
        let (_, id, kind) = self.pending_approval.take()?;
        Some((id, codex_approval_result(decision, kind)))
    }

    async fn observe_approval(
        &mut self,
        client: &mut CodexAsyncClient,
        msg: &mut ServerMessage,
        enabled: bool,
        events: &mpsc::UnboundedSender<IoEvent>,
    ) -> codex_codes::Result<bool> {
        if let ServerMessage::Notification(codex_codes::Notification::ServerRequestResolved(n)) =
            msg
        {
            use codex_codes::protocol_generated::types::RequestId as ResolvedId;
            let resolved = match &n.request_id {
                ResolvedId::Variant0(s) => codex_codes::RequestId::String(s.clone()),
                ResolvedId::Variant1(n) => codex_codes::RequestId::Integer(*n),
            };
            if self
                .pending_approval
                .as_ref()
                .is_some_and(|(_, id, _)| *id == resolved)
            {
                if let Some((request_id, _, _)) = self.pending_approval.take() {
                    let _ = events.send(IoEvent::Classified(
                        session_lib::AgentOutput::PermissionCancelled { request_id },
                    ));
                }
            }
        }
        if let ServerMessage::Request {
            id,
            request: ServerRequest::CmdExecApproval(p),
        } = msg
        {
            if matches!(
                p.kind,
                Some(codex_codes::CommandExecutionApprovalKind::HumanCommand)
            ) && !enabled
            {
                client
                    .respond(
                        id.clone(),
                        &CommandExecutionRequestApprovalResponse::cancel(),
                    )
                    .await?;
                return Ok(false);
            }
        }
        self.bind_approval(msg);
        Ok(true)
    }
}

/// Portal defaults layered onto the caller's `-c` overrides: keep `NO_COLOR`
/// out of codex's shells so tool output keeps its ANSI colour. `exclude`
/// removes the key; `set = { NO_COLOR = "" }` leaves it defined-but-empty,
/// which only some tools honour. Skipped when the caller set any shell-env
/// policy — theirs wins, and codex rejects `filters` alongside `exclude`.
const SHELL_ENV_POLICY: &str = "shell_environment_policy.";

fn with_portal_config_defaults(mut overrides: Vec<(String, String)>) -> Vec<(String, String)> {
    if !overrides
        .iter()
        .any(|(k, _)| k.starts_with(SHELL_ENV_POLICY))
    {
        overrides.push((
            format!("{SHELL_ENV_POLICY}exclude"),
            r#"["NO_COLOR"]"#.to_string(),
        ));
    }
    overrides
}
/// Background task for Codex sessions.
pub(crate) async fn codex_io_task(
    config: SessionConfig,
    mut command_rx: mpsc::UnboundedReceiver<IoCommand>,
    event_tx: mpsc::UnboundedSender<IoEvent>,
) {
    let session_id = config.session_id;
    let mut generated_media = crate::generated_media::GeneratedMediaNormalizer::new(&config);
    let codex_path = config.claude_path.as_deref().unwrap_or(Path::new("codex"));

    // Parse the user-supplied extra_args into (a) global `-c key=value`
    // codex config overrides and (b) plain trailing args, because the two
    // need to land in different positions on the spawned command line:
    //
    //   codex  -c k=v  app-server --listen stdio://  <trailing args>
    //          ^^^^^^^                               ^^^^^^^^^^^^^^^
    //          global  subcommand + builder-managed  per-subcommand
    //
    // (codex-codes 0.129.2 added `config_override` / `extra_args` on
    // AppServerBuilder; see SDK #135.)
    let mut overrides: Vec<(String, String)> = Vec::new();
    let mut trailing: Vec<String> = Vec::new();
    let mut iter = config.extra_args.iter();
    while let Some(tok) = iter.next() {
        if tok == "-c" || tok == "--config" {
            if let Some(pair) = iter.next() {
                if let Some((k, v)) = pair.split_once('=') {
                    overrides.push((k.to_string(), v.to_string()));
                    continue;
                } else {
                    // `-c key` with no `=value` — pass through unchanged
                    // so codex's own error surfaces if it's malformed.
                    trailing.push(tok.clone());
                    trailing.push(pair.clone());
                    continue;
                }
            }
        }
        trailing.push(tok.clone());
    }

    let overrides = with_portal_config_defaults(overrides);

    let mut builder = AppServerBuilder::new()
        .command(config.runtime_command.as_deref().unwrap_or(codex_path))
        .working_directory(&config.working_directory)
        // Exported so shell tools codex spawns inherit it — `agent-portal
        // message send` reads this as its first sender-attribution arm.
        // Without it, attribution depends on `CODEX_THREAD_ID` plus the
        // launcher's persisted thread map, which goes stale across thread
        // rotation (fork / new thread) and then sends silently degrade to the
        // backend's untyped "[portal message from <user>]" fallback. The
        // portal session id is stable for this app-server's whole life, so it
        // can't go stale the way the thread mapping does. Mirrors the muse
        // fix (#1635).
        .env("PORTAL_SESSION_ID", config.session_id.to_string());
    for (key, value) in config.portal_environment() {
        builder = builder.env(key, value);
    }
    for (k, v) in &overrides {
        builder = builder.config_override(k, v);
    }
    if !trailing.is_empty() {
        builder = builder.extra_args(trailing.iter().cloned());
    }
    let configured_model_fallback = configured_codex_model(&overrides, &trailing);

    tracing::info!(
        "Starting Codex app-server: {} app-server --listen stdio:// \
         ({} config override(s), {} extra arg(s))",
        codex_path.display(),
        overrides.len(),
        trailing.len(),
    );

    let connect = async {
        if !config.managed_human_checkpoints {
            return CodexAsyncClient::start_with(builder).await;
        }
        let mut client = CodexAsyncClient::spawn(builder).await?;
        client
            .initialize(&codex_codes::InitializeParams {
                client_info: codex_codes::ClientInfo {
                    name: "agent-portal".into(),
                    title: None,
                    version: shared::build_info::running().version.into(),
                },
                capabilities: Some(codex_codes::InitializeCapabilities {
                    experimental_api: Some(true),
                    required_human_approval: Some(true),
                    ..Default::default()
                }),
            })
            .await?;
        Ok(client)
    };
    let mut client = match connect.await {
        Ok(c) => c,
        Err(e) => {
            let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(format!(
                "Failed to start Codex app-server: {}",
                e
            ))));
            return;
        }
    };

    // Re-attach to a prior codex thread when this is a resume launch
    // (`config.resume == true`) and the proxy persisted a thread id from
    // the previous incarnation.
    let mut resumed_thread: Option<(String, Option<String>)> = None;
    if !config.resume
        && config.fork_from_session_id.is_some()
        && config.codex_fork_from_thread_id.is_none()
    {
        let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(
            "Codex fork requested but the launcher could not resolve the source thread id"
                .to_string(),
        )));
        return;
    }

    if let Some(fork_params) = codex_fork_params(&config) {
        let source = fork_params.thread_id.clone();
        match client.thread_fork(&fork_params).await {
            Ok(resp) => {
                let model = started_thread_model(resp.model, &configured_model_fallback);
                tracing::info!("Codex thread {} forked as {}", source, resp.thread.id);
                resumed_thread = Some((resp.thread.id, model));
            }
            Err(e) => {
                let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(format!(
                    "Failed to fork Codex thread {source}: {e}"
                ))));
                return;
            }
        }
    } else if config.resume {
        if let Some(prior) = config.codex_thread_id.as_ref() {
            let resume_params = ThreadResumeParams {
                thread_id: prior.clone(),
                // Leave cwd as None on resume — the app-server stored the
                // thread's working directory at first launch and we don't
                // want to override it from the launcher's POV.
                //
                // Skip full-history hydration: codex 0.153.x deprecates it
                // for paginated threads (upstream plans to remove the legacy
                // path), and we never read `thread.turns` — only `thread.id`
                // and `model`. The portal transcript rehydrates from the
                // backend's message-replay path independently. Should turn
                // paging ever be needed, the response carries
                // `turns_backwards_cursor` for `thread/turns/list`.
                exclude_turns: Some(true),
                ..ThreadResumeParams::default()
            };
            match client.thread_resume(&resume_params).await {
                Ok(resp) => {
                    tracing::info!("Codex thread resumed: {}", prior);
                    let model = started_thread_model(resp.model, &configured_model_fallback);
                    resumed_thread = Some((prior.clone(), model));
                }
                Err(e) => {
                    let reason = crate::cost::request_error(&e);
                    let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(format!(
                        "Could not resume Codex conversation {prior}: {reason}. No new conversation was created."
                    ))));
                    return;
                }
            }
        } else if config.codex_require_resume {
            let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(
                "Cannot resume: the saved Codex thread mapping is missing. Restore the mapping or fork a new session to start fresh. No new conversation was created.".into()
            )));
            return;
        } else {
            // Backend reconciliation can mark a never-launched desired session
            // as resumed. With no native mapping there may be no old thread;
            // retain that first-launch path, but never imply context survived.
            let _ = event_tx.send(IoEvent::RawOutput(shared::PortalMessage::reminder(
                "New Codex conversation".into(),
                "No native Codex conversation mapping was found. Starting a fresh conversation; an existing portal transcript remains visible but is not restored native Codex context.".into(),
            ).to_json()));
        }
    }

    let fresh_thread = resumed_thread.is_none();
    let (thread_id, thread_model) = match resumed_thread {
        Some(thread) => thread,
        None => {
            let thread_params = ThreadStartParams::default();
            match client.thread_start(&thread_params).await {
                Ok(resp) => {
                    let model = started_thread_model(resp.model, &configured_model_fallback);
                    if model.is_none() {
                        tracing::warn!(
                            "Codex thread {} started without a detectable model; turn metrics will warn until model metadata is available",
                            resp.thread.id
                        );
                    }
                    (resp.thread.id.clone(), model)
                }
                Err(e) => {
                    let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(
                        format!("Failed to start Codex thread: {}", e),
                    )));
                    return;
                }
            }
        }
    };

    tracing::info!("Codex thread ready: {}", thread_id);

    // Surface the thread id to the proxy so it can persist it for the
    // next resume of this session. Emitted once per spawn after either
    // thread_start or thread/resume returns.
    generated_media.set_main_thread(&thread_id);
    let _ = event_tx.send(IoEvent::CodexThreadId(thread_id.clone()));

    let _ = event_tx.send(IoEvent::RawOutput(to_raw_output(&ThreadStartedEvent::new(
        &thread_id,
    ))));

    let native_cost_baseline = crate::cost::read_thread_cost(&mut client, &thread_id).await;
    let mut native_cost = crate::cost::ThreadCostTracker::new(fresh_thread, native_cost_baseline);

    // Turn/queue/approval bookkeeping, gathered into a state struct with pure
    // transition methods (issue #917). `current_turn_id` tracks the turn being
    // driven so we can name it on `turn/interrupt` requests (codex-codes
    // 0.129.3 made both `thread_id` and `turn_id` required on
    // `TurnInterruptParams`): set when a `turn/started` notification arrives,
    // cleared when `turn/completed` arrives.
    let mut state = CodexIoState::default();
    let mut classifier = crate::classifier::CodexClassifier::default();
    let mut latest_token_usage: Option<(String, CodexUsageEvent)> = None;
    // Per-turn metrics tracker. `start`ed inside `start_codex_turn`,
    // updated as `ItemStarted` / `ItemCompleted` notifications come in,
    // finalized on `TurnCompleted`.
    let mut turn_tracker = TurnTracker::new(session_id);
    // Latest `ThreadTokenUsageUpdated` capture for the current turn so we
    // can plug it into the finalized `TurnMetrics`.
    let mut current_turn_usage: Option<codex_codes::TokenUsageBreakdown> = None;
    // Latched alongside `current_turn_usage` so the finalized `TurnMetrics`
    // carries the window for the context-usage gauge.
    let mut current_turn_context_window: Option<i64> = None;
    let mut current_turn_model: Option<String> = None;
    let mut subagent_token_tracker = CodexSubagentTokenTracker::new(thread_id.clone());
    // A native Codex `thread/fork` can have late or active-turn frames ready
    // before the portal websocket has replayed the durable fork notice. For a
    // forked session, the first portal input is the semantic branch point, so
    // wait for it before draining unsolicited app-server messages.
    let mut awaiting_initial_fork_input = !config.resume && config.fork_from_session_id.is_some();

    loop {
        if state.turn_active() {
            // Turn is active: drain server messages AND accept approval responses.
            tokio::select! {
                result = client.next_message() => {
                    match result {
                        Ok(Some(mut msg)) => {
                            if !crate::cost::is_parent_lifecycle(&msg, &thread_id) { continue; }
                            if let Err(e) = settle_unsupported_request(&mut client, &msg).await {
                                let _ = event_tx.send(IoEvent::Error(
                                    SessionError::CommunicationError(e.to_string()),
                                ));
                                break;
                            }
                            match state.observe_approval(&mut client, &mut msg, config.managed_human_checkpoints, &event_tx).await {
                                Ok(true) => {},
                                Ok(false) => continue,
                                Err(e) => { let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(e.to_string()))); break; }
                            }

                            // Peek for turn lifecycle so we can name the
                            // turn on later `turn/interrupt` requests, and
                            // feed the per-turn metrics tracker. We can't
                            // observe these via the typed handler below
                            // because it consumes the message.
                            if let codex_codes::ServerMessage::Notification(notif) = &msg {
                                if let codex_codes::Notification::TurnStarted(p) = notif {
                                    state.set_turn_id(&p.turn.id);
                                    current_turn_model = thread_model.clone();
                                    subagent_token_tracker.start_parent_turn();
                                }
                                if let codex_codes::Notification::ThreadStarted(p) = notif {
                                    subagent_token_tracker.observe_thread_started(
                                        &p.thread.id,
                                        p.thread.parent_thread_id.as_deref(),
                                    );
                                }
                                if let codex_codes::Notification::ModelRerouted(p) = notif {
                                    let matches_current_turn = state
                                        .current_turn_id()
                                        .is_some_and(|turn_id| turn_id == p.turn_id);
                                    if p.thread_id == thread_id && matches_current_turn {
                                        current_turn_model =
                                            non_empty_string(p.to_model.clone()).or_else(|| {
                                                current_turn_model.clone().or_else(|| {
                                                    thread_model.clone()
                                                })
                                            });
                                    }
                                }
                                if let codex_codes::Notification::ThreadTokenUsageUpdated(p) =
                                    notif
                                {
                                    let is_current_main_turn = p.thread_id == thread_id
                                        && state
                                            .current_turn_id()
                                            .is_some_and(|turn_id| turn_id == p.turn_id);
                                    if is_current_main_turn {
                                        latest_token_usage = Some((
                                            p.turn_id.clone(),
                                            CodexUsageEvent {
                                                last: p.token_usage.last.clone(),
                                                total: p.token_usage.total.clone(),
                                                model_context_window: p
                                                    .token_usage
                                                    .model_context_window,
                                            },
                                        ));
                                        // Latch the per-turn breakdown so the
                                        // finalized `TurnMetrics` can carry
                                        // the main-thread token counts.
                                        current_turn_usage = Some(p.token_usage.last.clone());
                                        current_turn_context_window =
                                            p.token_usage.model_context_window;
                                    } else {
                                        subagent_token_tracker
                                            .observe_token_usage(
                                                &p.thread_id,
                                                &p.turn_id,
                                                &p.token_usage.last,
                                            );
                                    }
                                }
                                // Content / tool frames for the metrics tracker.
                                // Pragmatic "first content frame" definition for
                                // codex: the first `ItemStarted` of an
                                // `agentMessage` item. Tool-style items
                                // (CommandExecution / FileChange / McpToolCall /
                                // DynamicToolCall / WebSearch / ImageGeneration /
                                // sub-agent starts) bump the tool
                                // count instead.
                                if let codex_codes::Notification::ItemStarted(p) = notif {
                                    use codex_codes::ThreadItemPayload;
                                    match &p.item.payload {
                                        ThreadItemPayload::AgentMessage { .. }
                                        | ThreadItemPayload::Reasoning { .. }
                                        | ThreadItemPayload::Plan { .. } => {
                                            if turn_tracker.is_running() {
                                                turn_tracker
                                                    .record_content_frame(Instant::now());
                                            }
                                        }
                                        item if crate::helpers::item_counts_as_tool(item) => {
                                            turn_tracker.record_tool_call();
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(turn_id) = notif.turn_id() {
                                    state.set_turn_id(turn_id);
                                }
                                if matches!(notif, codex_codes::Notification::TurnCompleted(_)) {
                                    state.clear_turn_id();
                                }
                            }

                            // Finalize the per-turn metrics before handing
                            // `msg` off to `handle_codex_server_message`
                            // (which consumes it). `TurnCompleted` carries
                            // `turn.status` (Completed / Interrupted /
                            // Failed) which becomes our `stop_reason`.
                            if let codex_codes::ServerMessage::Notification(
                                codex_codes::Notification::TurnCompleted(p),
                            ) = &msg
                            {
                                let completed_instant = Instant::now();
                                let completed_utc = chrono::Utc::now();
                                let total_cost_usd = if p.thread_id == thread_id {
                                    native_cost.observe(crate::cost::read_thread_cost(&mut client, &thread_id).await)
                                } else { None };
                                let status = match p.turn.status {
                                    codex_codes::TurnStatus::Completed => "completed",
                                    codex_codes::TurnStatus::Interrupted => "interrupted",
                                    codex_codes::TurnStatus::Failed => "failed",
                                    codex_codes::TurnStatus::InProgress => "in_progress",
                                };
                                let is_error = !matches!(
                                    p.turn.status,
                                    codex_codes::TurnStatus::Completed
                                );
                                let usage = current_turn_usage.take();
                                let model_context_window = current_turn_context_window.take();
                                let model = current_turn_model
                                    .clone()
                                    .or_else(|| thread_model.clone())
                                    .or_else(|| configured_model_fallback.clone());
                                let outcome = TurnOutcome {
                                    agent_type: shared::AgentType::Codex,
                                    model,
                                    service_tier: None,
                                    input_tokens: usage
                                        .as_ref()
                                        .map(|u| u.input_tokens)
                                        .unwrap_or(0),
                                    output_tokens: usage
                                        .as_ref()
                                        .map(|u| u.output_tokens)
                                        .unwrap_or(0),
                                    cache_creation_tokens: usage
                                        .as_ref()
                                        .and_then(|u| u.cache_write_input_tokens)
                                        .unwrap_or(0),
                                    cache_read_tokens: usage
                                        .as_ref()
                                        .map(|u| u.cached_input_tokens)
                                        .unwrap_or(0),
                                    thinking_tokens: usage
                                        .as_ref()
                                        .map(|u| u.reasoning_output_tokens)
                                        .unwrap_or(0),
                                    subagent_tokens: subagent_token_tracker
                                        .take_current_turn_tokens(),
                                    // Codex's `token_usage.last` is already the
                                    // per-turn value, so there is no separate
                                    // per-call snapshot to carry (#1517);
                                    // `context_tokens()` falls back to
                                    // `input_tokens`, which is that value.
                                    context_snapshot_tokens: None,
                                    stop_reason: Some(status.to_string()),
                                    is_error,
                                    total_cost_usd,
                                    model_context_window,
                                };
                                if let Some(mut metrics) = turn_tracker.finalize(
                                    completed_instant,
                                    completed_utc,
                                    outcome,
                                ) {
                                    metrics.id = Some(uuid::Uuid::new_v4());
                                    if metrics.has_known_model() {
                                        let _ = event_tx
                                            .send(IoEvent::TurnMetricsReady(Box::new(metrics)));
                                    } else {
                                        tracing::warn!(
                                            "Codex turn {} completed without model metadata for session {}; dropping turn metrics",
                                            p.turn.id,
                                            session_id
                                        );
                                    }
                                }
                                current_turn_model = None;
                                subagent_token_tracker.end_parent_turn();
                            }
                            let latest_usage_for_msg =
                                if let codex_codes::ServerMessage::Notification(
                                    codex_codes::Notification::TurnCompleted(p),
                                ) = &msg
                                {
                                    latest_token_usage
                                        .as_ref()
                                        .filter(|(turn_id, _)| turn_id == &p.turn.id)
                                        .map(|(_, usage)| usage)
                                } else {
                                    None
                                };
                            let generated = generated_media.normalize(&mut msg).await;
                            let (ok, turn_ended) = if let Some(output) = generated {
                                (event_tx.send(IoEvent::Classified(session_lib::AgentOutput::Visible(output))).is_ok(), false)
                            } else {
                                handle_codex_server_message(
                                    msg,
                                    &event_tx,
                                    latest_usage_for_msg,
                                    &mut classifier,
                                )
                            };
                            if turn_ended {
                                // Turn ended: `on_turn_ended` marks the state
                                // idle and drains at most one queued prompt.
                                if let Some((prompt, delivered, display_event, reasoning_effort)) =
                                    state.on_turn_ended()
                                {
                                    turn_tracker
                                        .start(Instant::now(), chrono::Utc::now());
                                    let started = start_codex_turn(
                                        &mut client,
                                        &thread_id,
                                        prompt,
                                        display_event,
                                        reasoning_effort,
                                        delivered,
                                        &event_tx,
                                    )
                                    .await;
                                    state.set_turn_active(started);
                                }
                            }
                            if !ok {
                                break;
                            }
                        }
                        Ok(None) => {
                            let _ = event_tx.send(IoEvent::Exited { code: 0 });
                            break;
                        }
                        Err(codex_codes::Error::Deserialization(parse_err)) => {
                            // Newer codex CLI versions emit frames whose
                            // typed param struct fails our bundled
                            // codex-codes schema (e.g. #703 — missing
                            // `callId` in 0.130 approval requests). The
                            // frame is lost.
                            //
                            // If the lost frame was a server→client
                            // request (`item/{commandExecution,fileChange}/requestApproval`),
                            // codex is now blocked on a reply we cannot
                            // send, because we never saw the request id.
                            // Result: the turn never completes,
                            // `turn_active` stays true, and subsequent user
                            // prompts wait behind the blocked turn.
                            //
                            // We can't recover the lost reply. Interrupt
                            // the turn so codex unblocks and emits
                            // `turn/completed` (Interrupted), which flips
                            // `turn_active` back to false through the
                            // normal path. Surface a `turn.failed` event
                            // + a portal message carrying the raw frame
                            // for upstream bug reports.
                            //
                            // codex-codes 0.129.3 (SDK #134) replaced the
                            // bare `Error::Json(serde_json::Error)` path
                            // with a structured `Error::Deserialization(ParseError)`
                            // that carries `raw_line`, `raw_json`, and
                            // `method` — so we can render the offending
                            // frame directly, no tracing-layer snooping.
                            let codex_codes::ParseError {
                                raw_line,
                                raw_json,
                                error_message,
                                method,
                            } = &parse_err;
                            tracing::warn!(
                                "Codex frame failed typed decode: {} (method={:?})",
                                error_message,
                                method
                            );
                            let event = TurnFailedEvent::new(format!(
                                "Codex emitted a frame this client could not parse ({}). \
                                 Interrupting the turn to recover \u{2014} please retry.",
                                error_message
                            ));
                            let _ = event_tx.send(IoEvent::RawOutput(to_raw_output(&event)));

                            let rendered = raw_json
                                .as_ref()
                                .and_then(|v| serde_json::to_string_pretty(v).ok())
                                .unwrap_or_else(|| raw_line.clone());
                            let portal_text = format!(
                                "**Codex frame failed to decode** \u{2014} `{}`{}\n\n\
                                 Paste the block below if reporting upstream \
                                 ([`meawoppl/rust-code-agent-sdks`](https://github.com/meawoppl/rust-code-agent-sdks/issues)):\n\n\
                                 ```json\n{}\n```",
                                error_message,
                                method.as_deref().map(|m| format!(" (`{}`)", m)).unwrap_or_default(),
                                rendered
                            );
                            let _ = event_tx.send(IoEvent::RawOutput(
                                shared::PortalMessage::text(portal_text).to_json(),
                            ));

                            let interrupt_params = TurnInterruptParams {
                                thread_id: thread_id.clone(),
                                turn_id: state
                                    .current_turn_id()
                                    .unwrap_or_default()
                                    .to_string(),
                            };
                            if let Err(e) = client.turn_interrupt(&interrupt_params).await {
                                tracing::error!(
                                    "turn_interrupt after decode failure failed: {} \
                                     \u{2014} forcing turn_active=false to unwedge",
                                    e
                                );
                                state.set_turn_active(false);
                            }
                            continue;
                        }
                        Err(e) => {
                            let _ = event_tx.send(IoEvent::Error(
                                SessionError::CommunicationError(e.to_string()),
                            ));
                            break;
                        }
                    }
                }
                Some(cmd) = command_rx.recv() => {
                    match cmd {
                        IoCommand::Permission {
                            request_id,
                            decision,
                        } => {
                            let Some((rid, result)) = state.take_approval(&request_id, &decision) else { continue };
                            if let Err(e) = client.respond(rid, &result).await {
                                tracing::error!("Failed to send Codex approval: {}", e);
                            }
                        }
                        IoCommand::UserInput {
                            text,
                            reasoning_effort,
                            delivered,
                            display_event,
                        } => {
                            if text.is_empty() {
                                if let Some(delivered) = delivered {
                                    let _ = delivered.send(Ok(()));
                                }
                            } else {
                                match state.route_input() {
                                    // Deliver mid-turn via `turn/steer` so the
                                    // input joins the ACTIVE turn's pending-input
                                    // queue (parity with claude, which steers
                                    // natively through stdin, #1283). This does
                                    // NOT start a new turn, so `turn_tracker` /
                                    // `subagent_token_tracker` are untouched — the
                                    // steered input belongs to the current turn's
                                    // metrics.
                                    InputRouting::Steer(turn_id) => {
                                        match steer_codex_turn(
                                            &mut client,
                                            &thread_id,
                                            &turn_id,
                                            text.clone(),
                                        )
                                        .await
                                        {
                                            Ok(resp) => {
                                                tracing::debug!(
                                                    "Steered Codex input into active turn {} (steer reported turn {})",
                                                    turn_id,
                                                    resp.turn_id
                                                );
                                                // Mirror the fresh-input echo so
                                                // the steered text still renders
                                                // in the transcript, then resolve
                                                // the delivery ack.
                                                emit_user_input_display(
                                                    &text,
                                                    display_event,
                                                    &event_tx,
                                                );
                                                if let Some(delivered) = delivered {
                                                    let _ = delivered.send(Ok(()));
                                                }
                                            }
                                            Err(e) => {
                                                // Typed steer failure (NoActiveTurn
                                                // / ExpectedTurnMismatch /
                                                // ActiveTurnNotSteerable /
                                                // EmptyInput) or transport error:
                                                // fall back to the pre-steer queue
                                                // behavior — byte-identical worst
                                                // case. The queued input emits its
                                                // display when it starts a turn at
                                                // turn end.
                                                tracing::debug!(
                                                    "turn/steer into turn {} failed ({}); queueing for turn end ({} pending)",
                                                    turn_id,
                                                    e,
                                                    state.queued_len() + 1
                                                );
                                                state.queue_prompt((
                                                    text,
                                                    delivered,
                                                    display_event,
                                                    reasoning_effort,
                                                ));
                                            }
                                        }
                                    }
                                    // Turn active but no turn id observed yet
                                    // (`StartTurn` can't occur here — turn_active
                                    // is true): queue for the turn-end drain.
                                    InputRouting::Queue | InputRouting::StartTurn => {
                                        tracing::debug!(
                                            "Codex input during active turn without a known turn id; queueing ({} pending)",
                                            state.queued_len() + 1
                                        );
                                        state.queue_prompt((
                                            text,
                                            delivered,
                                            display_event,
                                            reasoning_effort,
                                        ));
                                    }
                                }
                            }
                        }
                        IoCommand::Interrupt => {
                            // Cancel the in-flight turn. `turn/interrupt` needs
                            // both thread_id and turn_id; skip if we haven't seen
                            // a `turn/started` yet (nothing to name/cancel).
                            if let Some(turn_id) = state.current_turn_id() {
                                let params = TurnInterruptParams {
                                    thread_id: thread_id.clone(),
                                    turn_id: turn_id.to_string(),
                                };
                                if let Err(e) = client.turn_interrupt(&params).await {
                                    tracing::error!("Failed to interrupt Codex turn: {}", e);
                                }
                            }
                        }
                        IoCommand::Shutdown { completed } => {
                            let _ = completed.send(());
                            break;
                        }
                    }
                }
            }
        } else {
            if awaiting_initial_fork_input {
                match command_rx.recv().await {
                    Some(IoCommand::UserInput {
                        text,
                        reasoning_effort,
                        delivered,
                        display_event,
                    }) => {
                        if text.is_empty() {
                            if let Some(delivered) = delivered {
                                let _ = delivered.send(Ok(()));
                            }
                            continue;
                        }
                        awaiting_initial_fork_input = false;
                        turn_tracker.start(Instant::now(), chrono::Utc::now());
                        let started = start_codex_turn(
                            &mut client,
                            &thread_id,
                            text,
                            display_event,
                            reasoning_effort,
                            delivered,
                            &event_tx,
                        )
                        .await;
                        state.set_turn_active(started);
                    }
                    Some(IoCommand::Permission {
                        request_id,
                        decision,
                    }) => {
                        let Some((rid, result)) = state.take_approval(&request_id, &decision)
                        else {
                            continue;
                        };
                        if let Err(e) = client.respond(rid, &result).await {
                            tracing::error!("Failed to send pre-fork-input Codex approval: {}", e);
                        }
                    }
                    Some(IoCommand::Interrupt) => {
                        // No active turn — nothing to interrupt.
                    }
                    Some(IoCommand::Shutdown { completed }) => {
                        let _ = completed.send(());
                        break;
                    }
                    None => {
                        let _ = event_tx.send(IoEvent::Exited { code: 0 });
                        break;
                    }
                }
                continue;
            }

            // Keep draining app-server messages while idle. `turn/completed`
            // ends the active state, but Codex may have already queued a final
            // item/notice behind it. Waiting only on `command_rx` here strands
            // that output until the next user prompt wakes the active loop.
            tokio::select! {
                result = client.next_message() => {
                    match result {
                        Ok(Some(mut msg)) => {
                            if !crate::cost::is_parent_lifecycle(&msg, &thread_id) { continue; }
                            if let Err(e) = settle_unsupported_request(&mut client, &msg).await {
                                let _ = event_tx.send(IoEvent::Error(
                                    SessionError::CommunicationError(e.to_string()),
                                ));
                                break;
                            }
                            match state.observe_approval(&mut client, &mut msg, config.managed_human_checkpoints, &event_tx).await {
                                Ok(true) => {},
                                Ok(false) => continue,
                                Err(e) => { let _ = event_tx.send(IoEvent::Error(SessionError::CommunicationError(e.to_string()))); break; }
                            }

                            // An unsolicited turn start is not part of the
                            // normal request/response flow, but accepting it
                            // keeps the state machine honest if Codex emits one.
                            if let ServerMessage::Notification(
                                codex_codes::Notification::TurnStarted(p),
                            ) = &msg
                            {
                                state.set_turn_active(true);
                                state.set_turn_id(&p.turn.id);
                            }

                            let generated = generated_media.normalize(&mut msg).await;
                            let (ok, turn_ended) = if let Some(output) = generated {
                                (event_tx.send(IoEvent::Classified(session_lib::AgentOutput::Visible(output))).is_ok(), false)
                            } else {
                                handle_codex_server_message(msg, &event_tx, None, &mut classifier)
                            };
                            if turn_ended {
                                state.set_turn_active(false);
                                state.clear_turn_id();
                            }
                            if !ok {
                                break;
                            }
                        }
                        Ok(None) => {
                            let _ = event_tx.send(IoEvent::Exited { code: 0 });
                            break;
                        }
                        Err(codex_codes::Error::Deserialization(parse_err)) => {
                            // There is no active turn to interrupt, but the
                            // malformed late frame must still be visible and
                            // must not stop us draining later valid frames.
                            tracing::warn!(
                                "Idle Codex frame failed typed decode: {} (method={:?})",
                                parse_err.error_message,
                                parse_err.method
                            );
                            let event = TurnFailedEvent::new(format!(
                                "Codex emitted a late frame this client could not parse ({}).",
                                parse_err.error_message
                            ));
                            let _ = event_tx.send(IoEvent::RawOutput(to_raw_output(&event)));
                        }
                        Err(e) => {
                            let _ = event_tx.send(IoEvent::Error(
                                SessionError::CommunicationError(e.to_string()),
                            ));
                            break;
                        }
                    }
                }
                cmd = command_rx.recv() => match cmd {
                    Some(IoCommand::UserInput {
                        text,
                        reasoning_effort,
                        delivered,
                        display_event,
                    }) => {
                        if text.is_empty() {
                            if let Some(delivered) = delivered {
                                let _ = delivered.send(Ok(()));
                            }
                            continue;
                        }
                        turn_tracker.start(Instant::now(), chrono::Utc::now());
                        let started = start_codex_turn(
                            &mut client,
                            &thread_id,
                            text,
                            display_event,
                            reasoning_effort,
                            delivered,
                            &event_tx,
                        )
                        .await;
                        state.set_turn_active(started);
                    }
                    Some(IoCommand::Permission {
                        request_id,
                        decision,
                    }) => {
                        let Some((rid, result)) = state.take_approval(&request_id, &decision) else { continue };
                        if let Err(e) = client.respond(rid, &result).await {
                            tracing::error!("Failed to send idle Codex approval: {}", e);
                        }
                    }
                    Some(IoCommand::Interrupt) => {
                        // No active turn — nothing to interrupt.
                    }
                    Some(IoCommand::Shutdown { completed }) => {
                        let _ = completed.send(());
                        break;
                    }
                    None => {
                        let _ = event_tx.send(IoEvent::Exited { code: 0 });
                        break;
                    }
                }
            }
        }
    }
}

async fn start_codex_turn(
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
fn emit_user_input_display(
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
async fn steer_codex_turn(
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

fn steer_params(thread_id: &str, expected_turn_id: &str, text: String) -> TurnSteerParams {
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

async fn start_codex_turn_request(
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

fn codex_reasoning_effort(effort: shared::ReasoningEffort) -> codex_codes::ReasoningEffort {
    codex_codes::ReasoningEffort(effort.as_str().to_string())
}

fn turn_start_params(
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

/// The reply to a ChatGPT token refresh. Codex asks for one only when its
/// client supplied the tokens (`chatgptAuthTokens` sign-in); Portal never
/// does, since its sessions use the computer's own Codex sign-in, which
/// Codex refreshes itself. So there is nothing to hand back, only this.
const TOKEN_REFRESH_UNSUPPORTED: &str = "Agent Portal does not supply ChatGPT tokens; sign in to Codex on this computer (codex login) and restart the session";

/// Answer the server requests Portal settles itself, so Codex never waits on
/// one: a ChatGPT token refresh gets an error at once. The request carries an
/// account id, which is never logged. An `Err` is a transport failure, for the
/// caller to end the session on as it would any other.
///
/// TODO(SDK #496): only requests that reach this loop are answered. One that
/// arrives while our own `client.request` awaits a reply is buffered by the
/// SDK until that reply comes, which deadlocks if Codex holds the reply for it.
async fn settle_unsupported_request(
    client: &mut CodexAsyncClient,
    msg: &ServerMessage,
) -> codex_codes::Result<()> {
    let ServerMessage::Request {
        id,
        request: ServerRequest::ChatgptAuthTokensRefresh(_),
    } = msg
    else {
        return Ok(());
    };
    tracing::warn!(
        "Codex asked for a ChatGPT token refresh (request {}); answering that Portal cannot supply tokens",
        format_request_id(id)
    );
    client
        .respond_error(id.clone(), -32000, TOKEN_REFRESH_UNSUPPORTED)
        .await
}

fn approval_response_kind(msg: &ServerMessage) -> Option<(String, CodexApprovalResponseKind)> {
    let ServerMessage::Request { id, request } = msg else {
        return None;
    };
    let kind = match request {
        ServerRequest::CmdExecApproval(p)
            if matches!(
                p.kind,
                Some(codex_codes::CommandExecutionApprovalKind::HumanCommand)
            ) =>
        {
            CodexApprovalResponseKind::HumanCommand
        }
        ServerRequest::CmdExecApproval(_)
        | ServerRequest::FileChangeApproval(_)
        | ServerRequest::PermissionsRequestApproval(_)
        | ServerRequest::ToolRequestUserInput(_)
        | ServerRequest::McpServerElicitationRequest(_) => CodexApprovalResponseKind::AcceptDecline,
        ServerRequest::ExecCommandApproval(_) => CodexApprovalResponseKind::ExecApprovedDenied,
        ServerRequest::ApplyPatchApproval(_) => CodexApprovalResponseKind::ApplyPatchApprovedDenied,
        _ => return None,
    };
    Some((format_request_id(id), kind))
}

/// Keep a model name only when it is usable: non-blank and not the `"unknown"`
/// placeholder the server sends when it has nothing to report.
///
/// Blank handling lives in `shared::strings` (single home for the trim-check
/// shape); only the codex-specific `"unknown"` rejection stays here. This
/// rejects a narrower set than `TurnMetrics::has_known_model`, which also
/// rejects `"<synthetic>"` — the two guard different things (model resolution
/// vs telemetry validity), so keep them separate.
fn non_empty_string(value: String) -> Option<String> {
    shared::strings::owned_non_blank(&value)
        .filter(|trimmed| !trimmed.eq_ignore_ascii_case("unknown"))
}

/// Resolve the model a freshly resumed/started thread reports, falling back to
/// the configured model when the server didn't surface one. Shared by the
/// `thread_resume` and `thread_start` arms so the fallback policy stays in one
/// place. (The per-turn current→thread→configured resolution is a distinct
/// precedence and intentionally not folded in here.)
fn started_thread_model(
    resp_model: String,
    configured_fallback: &Option<String>,
) -> Option<String> {
    non_empty_string(resp_model).or_else(|| configured_fallback.clone())
}

#[derive(Debug, Clone)]
struct CodexSubagentTokenTracker {
    parent_thread_id: String,
    subagent_thread_ids: HashSet<String>,
    parent_turn_active: bool,
    current_turn_tokens_by_child_turn: HashMap<(String, String), i64>,
}

impl CodexSubagentTokenTracker {
    fn new(parent_thread_id: String) -> Self {
        Self {
            parent_thread_id,
            subagent_thread_ids: HashSet::new(),
            parent_turn_active: false,
            current_turn_tokens_by_child_turn: HashMap::new(),
        }
    }

    fn start_parent_turn(&mut self) {
        self.parent_turn_active = true;
        self.current_turn_tokens_by_child_turn.clear();
    }

    fn end_parent_turn(&mut self) {
        self.parent_turn_active = false;
    }

    fn observe_thread_started(&mut self, thread_id: &str, parent_thread_id: Option<&str>) {
        if parent_thread_id == Some(self.parent_thread_id.as_str()) {
            self.subagent_thread_ids.insert(thread_id.to_string());
        }
    }

    fn observe_token_usage(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        usage: &codex_codes::TokenUsageBreakdown,
    ) {
        if !self.parent_turn_active || !self.subagent_thread_ids.contains(thread_id) {
            return;
        }
        self.current_turn_tokens_by_child_turn.insert(
            (thread_id.to_string(), turn_id.to_string()),
            token_breakdown_total(usage),
        );
    }

    fn take_current_turn_tokens(&mut self) -> i64 {
        let total = self.current_turn_tokens_by_child_turn.values().sum();
        self.current_turn_tokens_by_child_turn.clear();
        total
    }
}

fn token_breakdown_total(usage: &codex_codes::TokenUsageBreakdown) -> i64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.input_tokens
            + usage.cached_input_tokens
            + usage.cache_write_input_tokens.unwrap_or(0)
            + usage.output_tokens
            + usage.reasoning_output_tokens
    }
}

fn configured_codex_model(overrides: &[(String, String)], trailing: &[String]) -> Option<String> {
    overrides
        .iter()
        .find_map(|(key, value)| {
            key.eq_ignore_ascii_case("model")
                .then(|| non_empty_string(value.clone()))
                .flatten()
        })
        .or_else(|| trailing_codex_model(trailing))
}

fn trailing_codex_model(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--model" || arg == "-m" {
            if let Some(value) = iter.next() {
                if let Some(model) = non_empty_string(value.clone()) {
                    return Some(model);
                }
            }
            continue;
        }

        if let Some(value) = arg.strip_prefix("--model=") {
            if let Some(model) = non_empty_string(value.to_string()) {
                return Some(model);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {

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
        let params = codex_fork_params(&config).expect("fork params");
        assert_eq!(params.thread_id, "parent-thread");
        assert_eq!(params.last_turn_id.as_deref(), Some("turn-7"));
        assert_eq!(params.cwd.as_deref(), Some("/tmp/fork-worktree"));
        assert!(codex_fork_params(&SessionConfig::default()).is_none());

        let resumed = SessionConfig {
            resume: true,
            ..config
        };
        assert!(codex_fork_params(&resumed).is_none());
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
        let exec_denied =
            codex_approval_result(&deny, CodexApprovalResponseKind::ExecApprovedDenied);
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
}

/// `codex_io_task` against a fake app-server: a shell script standing in for
/// the `codex` binary that answers the handshake, starts a thread and a turn,
/// and asks for a ChatGPT token refresh while idle and mid-turn.
#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod token_refresh_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    /// A fake `codex` that logs every line Portal writes to it. In `close`
    /// mode it exits right after asking for the idle refresh.
    fn fake_codex(dir: &Path, mode: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let log = dir.join("from-portal.log");
        let script = dir.join("codex");
        let body = format!(
            r#"#!/bin/sh
LOG='{log}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  id=$(printf '%s' "$line" | sed -n 's/^{{"id":\([0-9][0-9]*\),"method":.*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/^{{"id":[0-9]*,"method":"\([^"]*\)".*/\1/p')
  [ -z "$id" ] && continue
  case "$method" in
    thread/resume)
      printf '{{"id":%s,"error":{{"code":-32000,"message":"resume refused","data":{{"type":"modelProviderMismatch","modelProvider":"original","currentModelProvider":"current"}}}}}}\n' "$id" ;;
    thread/start)
      printf '{{"id":%s,"result":{{"approvalPolicy":"never","cwd":"/tmp","thread":{{"id":"thread-1"}}}}}}\n' "$id"
      printf '{{"id":"refresh-idle","method":"account/chatgptAuthTokens/refresh","params":{{"reason":"unauthorized","previousAccountId":"acct-secret"}}}}\n'
      if [ '{mode}' = checkpoint ]; then
        printf '{{"id":"managed-id","method":"item/commandExecution/requestApproval","params":{{"threadId":"thread-1","turnId":"turn-1","itemId":"item-1","command":"test","cwd":"/tmp","kind":"humanCommand","startedAtMs":0}}}}\n'
      fi
      [ '{mode}' = close ] && exit 0 ;;
    turn/start)
      printf '{{"id":%s,"result":{{"turn":{{"id":"turn-1","status":"inProgress"}}}}}}\n' "$id"
      printf '{{"id":"refresh-active","method":"account/chatgptAuthTokens/refresh","params":{{"reason":"unauthorized","previousAccountId":"acct-secret"}}}}\n' ;;
    *)
      printf '{{"id":%s,"result":{{}}}}\n' "$id" ;;
  esac
done
"#,
            log = log.display(),
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, log)
    }

    fn config(dir: &Path, codex: std::path::PathBuf) -> SessionConfig {
        SessionConfig {
            claude_path: Some(codex),
            working_directory: dir.to_path_buf(),
            ..Default::default()
        }
    }

    /// Wait (bounded) for Portal's reply to the request `id`.
    async fn reply_to(log: &Path, id: &str) -> String {
        let needle = format!(r#""id":"{id}""#);
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let lines = std::fs::read_to_string(log).unwrap_or_default();
                if let Some(line) = lines.lines().find(|l| l.contains(&needle)) {
                    return line.to_string();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no reply to {id}"))
    }

    fn assert_refused(reply: &str) {
        let reply: serde_json::Value = serde_json::from_str(reply).unwrap();
        assert_eq!(reply["error"]["code"], -32000, "{reply}");
        assert_eq!(reply["error"]["message"], TOKEN_REFRESH_UNSUPPORTED);
        assert!(reply.get("result").is_none());
    }

    #[tokio::test]
    async fn native_checkpoints_negotiate_and_accept_only_one_time_decisions() {
        use shared::HumanDecision::{Allow, Cancel, Deny};
        for (decision, expected) in [
            (None, "cancel"),
            (Some(Allow), "accept"),
            (Some(Deny), "decline"),
            (Some(Cancel), "cancel"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (binary, log) = fake_codex(dir.path(), "checkpoint");
            let mut cfg = config(dir.path(), binary);
            cfg.managed_human_checkpoints = decision.is_some();
            let (tx, rx) = mpsc::unbounded_channel();
            let (events, mut stream) = mpsc::unbounded_channel();
            let task = tokio::spawn(codex_io_task(cfg, rx, events));
            if let Some(choice) = decision {
                let id = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        match stream.recv().await.expect("app-server exited") {
                            IoEvent::Classified(session_lib::AgentOutput::PermissionRequest {
                                request_id,
                                ..
                            }) => break request_id,
                            IoEvent::Error(err) => panic!("app-server error: {err}"),
                            _ => {}
                        }
                    }
                })
                .await
                .expect("expected native checkpoint");
                assert_ne!(id, "managed-id");
                tx.send(IoCommand::Permission {
                    request_id: id,
                    decision: PermissionDecision {
                        human_decision: Some(choice),
                        allow: choice == Allow,
                        ..Default::default()
                    },
                })
                .unwrap();
            }
            let reply: serde_json::Value =
                serde_json::from_str(&reply_to(&log, "managed-id").await).unwrap();
            let result = reply["result"].as_object().expect("structured decision");
            assert_eq!(result.len(), 1);
            assert_eq!(result["decision"], expected);
            let lines = std::fs::read_to_string(log).unwrap();
            let init: serde_json::Value =
                serde_json::from_str(lines.lines().next().unwrap()).unwrap();
            let capabilities = &init["params"]["capabilities"];
            assert_eq!(
                capabilities["experimentalApi"].as_bool().unwrap_or(false),
                decision.is_some()
            );
            assert_eq!(
                capabilities["requiredHumanApproval"]
                    .as_bool()
                    .unwrap_or(false),
                decision.is_some()
            );
            drop(tx);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn first_launch_reconcile_without_mapping_remains_possible_and_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let (codex, _) = fake_codex(dir.path(), "serve");
        let mut config = config(dir.path(), codex);
        config.resume = true;
        let (_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let task = tokio::spawn(codex_io_task(config, command_rx, event_tx));
        let mut explained = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = events.recv().await {
                match event {
                    IoEvent::RawOutput(value)
                        if value
                            .to_string()
                            .contains("No native Codex conversation mapping") =>
                    {
                        explained = true
                    }
                    IoEvent::CodexThreadId(_) => break,
                    IoEvent::Error(error) => panic!("first launch failed: {error}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(explained);
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn provider_resume_failure_is_visible_and_never_creates_a_fresh_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (codex, log) = fake_codex(dir.path(), "serve");
        let mut config = config(dir.path(), codex);
        config.resume = true;
        config.codex_thread_id = Some("original-thread".into());
        config.codex_require_resume = false; // The ordinary path must be safe too.
        let (_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, mut events) = mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(5),
            codex_io_task(config, command_rx, event_tx),
        )
        .await
        .unwrap();
        let mut errors = vec![];
        while let Ok(event) = events.try_recv() {
            if let IoEvent::Error(error) = event {
                errors.push(error.to_string());
            }
        }
        assert!(
            errors
                .iter()
                .any(|error| error.contains("configured for current")
                    && error.contains("No new conversation was created")),
            "{errors:?}"
        );
        let requests = std::fs::read_to_string(log).unwrap();
        assert!(requests.contains("thread/resume"));
        assert!(!requests.contains("thread/start"));
    }

    #[tokio::test]
    async fn token_refresh_is_refused_while_idle_and_mid_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (codex, log) = fake_codex(dir.path(), "serve");
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(codex_io_task(
            config(dir.path(), codex),
            command_rx,
            event_tx,
        ));

        assert_refused(&reply_to(&log, "refresh-idle").await);

        command_tx
            .send(IoCommand::UserInput {
                text: "hello".into(),
                reasoning_effort: None,
                delivered: None,
                display_event: None,
            })
            .unwrap();
        assert_refused(&reply_to(&log, "refresh-active").await);

        // One notice per refresh in the transcript, and no transport error:
        // the session kept running.
        let mut notices = 0;
        let collect = |event: IoEvent, notices: &mut usize| match event {
            IoEvent::Error(_) => panic!("transport error raised"),
            IoEvent::Classified(session_lib::AgentOutput::Visible(v))
                if v.to_string().contains("sign-in needs renewing") =>
            {
                *notices += 1
            }
            _ => {}
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            while notices < 2 {
                let event = event_rx.recv().await.expect("event stream open");
                collect(event, &mut notices);
            }
        })
        .await
        .expect("a notice for each refresh");
        tokio::time::sleep(Duration::from_millis(300)).await;
        while let Ok(event) = event_rx.try_recv() {
            collect(event, &mut notices);
        }
        assert_eq!(notices, 2);

        // Exactly one reply to each request, and neither the account id nor
        // any token went back to Codex.
        let sent = std::fs::read_to_string(&log).unwrap();
        for id in ["refresh-idle", "refresh-active"] {
            let needle = format!(r#""id":"{id}""#);
            assert_eq!(
                sent.lines().filter(|l| l.contains(&needle)).count(),
                1,
                "{id}"
            );
        }
        assert!(!sent.contains("acct-secret"));
        task.abort();
    }

    /// Codex goes away right after asking: whether the reply fails to write
    /// or the read sees EOF first, the task ends within a bound.
    #[tokio::test]
    async fn a_closed_transport_after_a_refresh_ends_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let (codex, _log) = fake_codex(dir.path(), "close");
        let (_command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(20),
            codex_io_task(config(dir.path(), codex), command_rx, event_tx),
        )
        .await
        .expect("the I/O task ends once Codex is gone");
        let ended = std::iter::from_fn(|| event_rx.try_recv().ok())
            .any(|event| matches!(event, IoEvent::Error(_) | IoEvent::Exited { .. }));
        assert!(ended, "the session hears that Codex is gone");
    }
}
