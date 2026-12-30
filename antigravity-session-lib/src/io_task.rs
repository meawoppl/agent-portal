use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use antigravity_codes::protocol::{
    CallHookResponse, EmptyResult, FileEditToolConfig, HarnessSideTools, InputEvent,
    OutputEventEvent, PolicyConfig, PolicyConfigWorkspaceContainment, PolicyDecisionResponse,
    PolicyEvaluationOutcome, RunCommandToolConfig, StepUpdate, StepUpdateSource, StepUpdateState,
    StepUpdateTarget, ToolConfirmation, ToolResponse, TrajectoryStateUpdate,
    TrajectoryStateUpdateState, UsageMetadata, UserQuestionsResponse, WriteToFileToolConfig,
};
use antigravity_codes::steps::{Step, StepAssembler, StepKind};
use antigravity_codes::{HarnessOptions, ModelBuilder, RawClient};
use serde::Serialize;
use session_lib::io::{IoCommand, IoEvent};
use session_lib::snapshot::SessionConfig;
use session_lib::turn_tracker::{TurnOutcome, TurnTracker};
use shared::live_preview::{
    LivePreview, LivePreviewKey, LivePreviewKind, LIVE_PREVIEW_BYTES, LIVE_PREVIEW_ITEMS,
};
use shared::LocalFrame;
use tokio::sync::{mpsc, oneshot};

use crate::DEFAULT_MODEL;

type Delivery = Option<oneshot::Sender<session_lib::io::InputDeliveryResult>>;

struct PendingInput {
    text: String,
    delivered: Delivery,
    display_event: Option<Box<serde_json::Value>>,
}

enum TurnResult {
    Complete { queued: VecDeque<PendingInput> },
    Shutdown { completed: oneshot::Sender<()> },
    Closed,
}

pub async fn antigravity_io_task(
    config: SessionConfig,
    mut command_rx: mpsc::UnboundedReceiver<IoCommand>,
    event_tx: mpsc::UnboundedSender<IoEvent>,
) {
    let _ = event_tx.send(IoEvent::AgentStarted { pid: None });
    let mut queued = VecDeque::new();
    let mut turn_tracker = TurnTracker::new(config.session_id);

    loop {
        let pending = match queued.pop_front() {
            Some(pending) => pending,
            None => match command_rx.recv().await {
                Some(IoCommand::UserInput {
                    text,
                    delivered,
                    display_event,
                    ..
                }) => PendingInput {
                    text,
                    delivered,
                    display_event,
                },
                Some(IoCommand::Permission { request_id, .. }) => {
                    tracing::debug!(
                        request_id = %request_id,
                        "antigravity: ignoring portal permission response; localharness uses its own request frames"
                    );
                    continue;
                }
                Some(IoCommand::Interrupt) => {
                    tracing::debug!("antigravity: interrupt outside an active turn");
                    continue;
                }
                Some(IoCommand::Shutdown { completed }) => {
                    let _ = completed.send(());
                    break;
                }
                None => break,
            },
        };

        if pending.text.is_empty() {
            if let Some(delivered) = pending.delivered {
                let _ = delivered.send(Ok(()));
            }
            continue;
        }

        turn_tracker.start(Instant::now(), chrono::Utc::now());
        match run_turn(
            &config,
            pending,
            &mut command_rx,
            &mut turn_tracker,
            &event_tx,
        )
        .await
        {
            TurnResult::Complete {
                queued: mut newly_queued,
            } => {
                append_after_existing(&mut queued, &mut newly_queued);
            }
            TurnResult::Closed => break,
            TurnResult::Shutdown { completed } => {
                let _ = completed.send(());
                break;
            }
        }
    }
}

async fn run_turn(
    config: &SessionConfig,
    pending: PendingInput,
    command_rx: &mut mpsc::UnboundedReceiver<IoCommand>,
    turn_tracker: &mut TurnTracker,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) -> TurnResult {
    let mut queued = VecDeque::new();
    let model = selected_model(config);
    let options = match build_harness_options(config, &model) {
        Ok(options) => options,
        Err(message) => {
            fail_delivery(pending.delivered, &message);
            emit_error(event_tx, message);
            return TurnResult::Complete { queued };
        }
    };

    let mut client = match RawClient::launch(options).await {
        Ok(client) => client,
        Err(e) => {
            let message = format!("Antigravity launch failed: {e}");
            fail_delivery(pending.delivered, &message);
            emit_error(event_tx, message);
            return TurnResult::Complete { queued };
        }
    };

    let cascade_id = config.session_id.to_string();
    if let Err(message) = validate_cascade_id(&cascade_id, client.cascade_id()) {
        fail_delivery(pending.delivered, &message);
        emit_error(event_tx, message);
        shutdown_client(client, event_tx).await;
        return TurnResult::Complete { queued };
    }
    let mut assembler = StepAssembler::new(Some(cascade_id.clone()));
    warm_assembler(&mut assembler, &client);
    let mut reply_routes = HashSet::new();

    if let Err(e) = client.send(&InputEvent::user(&pending.text)).await {
        let message = format!("Antigravity input failed: {e}");
        fail_delivery(pending.delivered, &message);
        emit_error(event_tx, message);
        shutdown_client(client, event_tx).await;
        return TurnResult::Complete { queued };
    }

    emit_user_input_display(&pending.text, pending.display_event, event_tx);
    if let Some(delivered) = pending.delivered {
        let _ = delivered.send(Ok(()));
    }

    let initial_usage = client.initialize_response().cumulative_usage.clone();
    let new_conversation = client.initialize_response().history.is_empty();
    let mut latest_usage = initial_usage.clone();
    let mut verdict = TurnVerdict::default();

    loop {
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(IoCommand::UserInput {
                        text,
                        delivered,
                        display_event,
                        ..
                    }) => {
                        queued.push_back(PendingInput { text, delivered, display_event });
                    }
                    Some(IoCommand::Permission { request_id, .. }) => {
                        tracing::debug!(
                            request_id = %request_id,
                            "antigravity: ignoring portal permission response while turn is active"
                        );
                    }
                    Some(IoCommand::Interrupt) => {
                        let _ = client.send(&InputEvent::halt()).await;
                    }
                    Some(IoCommand::Shutdown { completed }) => {
                        let _ = client.send(&InputEvent::halt()).await;
                        shutdown_client(client, event_tx).await;
                        return TurnResult::Shutdown { completed };
                    }
                    None => {
                        shutdown_client(client, event_tx).await;
                        return TurnResult::Closed;
                    }
                }
            }
            event = client.next_event() => {
                match event {
                    Ok(Some(event)) => {
                        match event.into_event() {
                            Some(OutputEventEvent::StepUpdate(update)) => {
                                if let Some(step) = handle_step_update(
                                    update,
                                    &mut assembler,
                                    &mut reply_routes,
                                    &mut client,
                                    turn_tracker,
                                    event_tx,
                                ).await {
                                    verdict.record_step(&step, assembler.main_trajectory());
                                }
                            }
                            Some(OutputEventEvent::TrajectoryStateUpdate(update)) => {
                                let is_main = update
                                    .trajectory_id
                                    .as_deref()
                                    .is_some_and(|id| assembler.is_main(id));
                                emit_antigravity_event(
                                    event_tx,
                                    value_or_null(AntigravityTrajectoryEvent {
                                        frame_type: "antigravity_event",
                                        event: "trajectory_state_update",
                                        trajectory_id: update.trajectory_id.clone(),
                                        state: update.state.as_ref().map(|s| s.as_str().to_string()),
                                        is_main,
                                        error: update.error.clone(),
                                        error_code: update.error_code.clone(),
                                        stop_reason: update.stop_reason.as_ref().map(|s| s.as_str().to_string()),
                                    }),
                                );
                                if is_main && verdict.record_main_trajectory(&update) {
                                    break;
                                }
                            }
                            Some(OutputEventEvent::UsageUpdate(update)) => {
                                if let Some(total) = update.total {
                                    latest_usage = Some(total);
                                }
                            }
                            Some(OutputEventEvent::PolicyDecisionRequest(request)) => {
                                let response = PolicyDecisionResponse {
                                    request_id: request.request_id,
                                    outcome: Some(PolicyEvaluationOutcome::Deny),
                                    deny_reason: Some(
                                        "Agent Portal has no approval for this Antigravity policy request".to_string(),
                                    ),
                                };
                                let _ = client.send(&InputEvent::policy_response(response)).await;
                            }
                            Some(OutputEventEvent::ToolCall(call)) => {
                                let id = call.id.unwrap_or_default();
                                let response = ToolResponse::error(
                                    id,
                                    "Agent Portal Antigravity preview does not execute client-side tools",
                                );
                                let _ = client.send(&InputEvent::tool_response(response)).await;
                            }
                            Some(OutputEventEvent::CallHookRequest(request)) => {
                                let response = CallHookResponse {
                                    request_id: request.request_id,
                                    empty_result: Some(EmptyResult::default()),
                                    ..Default::default()
                                };
                                let _ = client.send(&InputEvent::hook_response(response)).await;
                            }
                            Some(OutputEventEvent::SessionEndResponse(_)) => {
                                break;
                            }
                            Some(OutputEventEvent::InitializeConversationResponse(_)) | None => {}
                        }
                    }
                    Ok(None) => {
                        verdict.fail("socket_closed");
                        break;
                    }
                    Err(e) => {
                        let message = format!("Antigravity stream failed: {e}");
                        emit_error(event_tx, message);
                        verdict.fail("stream_error");
                        break;
                    }
                }
            }
        }
    }

    if !shutdown_client(client, event_tx).await {
        verdict.is_error = true;
        verdict.stop_reason = Some("shutdown_error".into());
    }
    emit_turn_end(
        turn_tracker,
        model,
        latest_usage.as_ref(),
        initial_usage.as_ref(),
        new_conversation,
        verdict,
        event_tx,
    );

    TurnResult::Complete { queued }
}

/// How a turn ended. The turn loop records into it, and [`emit_turn_end`]
/// reports it once to both the turn metrics and the transcript's terminal
/// frame, so the two never disagree.
#[derive(Debug, Default)]
struct TurnVerdict {
    stop_reason: Option<String>,
    is_error: bool,
    /// Steps seen this turn as tool calls, by trajectory and index. A step's
    /// terminal update can be sparse (only identity and `errorMessage`, so it
    /// carries no tool payload), and `Step::update` is that latest update, so
    /// a failure is attributed to its call by key. Only updates that carry
    /// both a step index and a trajectory id are keyed: the assembler
    /// defaults missing identity to step zero of the empty trajectory, which
    /// would let an unkeyed main error inherit an unrelated call.
    tool_steps: HashSet<(String, u32)>,
}

impl TurnVerdict {
    /// Record a failure, keeping the first reason.
    fn fail(&mut self, reason: &str) {
        self.is_error = true;
        self.stop_reason.get_or_insert_with(|| reason.to_string());
    }

    fn record_step(&mut self, step: &Step, main_trajectory: Option<&str>) {
        let keyed = step.update.step_index.is_some()
            && step
                .update
                .trajectory_id
                .as_deref()
                .is_some_and(|id| !id.is_empty());
        let key = keyed.then(|| (step.trajectory_id.clone(), step.step_index));
        let direct = is_tool_call(step);
        if let (true, Some(key)) = (direct, &key) {
            self.tool_steps.insert(key.clone());
        }
        let tool = direct || key.is_some_and(|key| self.tool_steps.contains(&key));
        if step_fails_turn(step, main_trajectory, tool) {
            self.fail("step_error");
        }
    }

    /// Record a main-trajectory state update; `true` when it ends the turn.
    /// The main trajectory's own error is the authoritative turn failure,
    /// even when no error step preceded it.
    fn record_main_trajectory(&mut self, update: &TrajectoryStateUpdate) -> bool {
        if trajectory_failed(update) {
            self.fail("trajectory_error");
        }
        match update.state {
            Some(TrajectoryStateUpdateState::FullyIdle) => {
                if let Some(reason) = &update.stop_reason {
                    self.stop_reason = Some(reason.as_str().to_string());
                }
                true
            }
            Some(TrajectoryStateUpdateState::Cancelled) => {
                self.is_error = true;
                self.stop_reason = Some("cancelled".to_string());
                true
            }
            _ => false,
        }
    }
}

/// Report the turn's end: its metrics and the terminal transcript frame, both
/// from the same verdict.
fn emit_turn_end(
    turn_tracker: &mut TurnTracker,
    model: String,
    latest_usage: Option<&UsageMetadata>,
    initial_usage: Option<&UsageMetadata>,
    new_conversation: bool,
    verdict: TurnVerdict,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) {
    finalize_turn_metrics(
        turn_tracker,
        &model,
        latest_usage,
        initial_usage,
        verdict.stop_reason.clone(),
        verdict.is_error,
        event_tx,
    );
    emit_antigravity_event(
        event_tx,
        value_or_null(AntigravityTurnCompleted {
            frame_type: "antigravity_turn_completed",
            model,
            stop_reason: verdict.stop_reason,
            is_error: verdict.is_error,
            thinking_tokens: turn_thinking_tokens(latest_usage, initial_usage, new_conversation),
        }),
    );
}

/// Whether a step's error fails the turn: only an error step of the main
/// conversation does. A failed tool call is the call's outcome, shown on its
/// card, and the model can recover from it, as with Claude and Codex.
/// `tool_call` says whether this step is a call, from its payload now or
/// earlier in the turn: an update carrying an error object classifies as
/// `Error` even alongside the tool's payload, and a sparse terminal update
/// carries no payload at all. A subagent's error is
/// its own; the main trajectory reports whether the turn failed. A step
/// without a trajectory id is treated as main so a genuine failure is kept.
fn step_fails_turn(step: &Step, main_trajectory: Option<&str>, tool_call: bool) -> bool {
    let failed = matches!(step.kind, StepKind::Error)
        || matches!(step.state, StepUpdateState::Error)
        || step.error_message.is_some();
    let main = step.trajectory_id.is_empty()
        || main_trajectory.is_none_or(|main| main == step.trajectory_id);
    failed && main && !tool_call
}

/// Whether a main trajectory state update reports a failure.
fn trajectory_failed(update: &TrajectoryStateUpdate) -> bool {
    let present = |value: &Option<String>| value.as_deref().is_some_and(|s| !s.trim().is_empty());
    present(&update.error) || present(&update.error_code)
}

fn is_tool_call(step: &Step) -> bool {
    let update = &step.update;
    !matches!(
        step.kind,
        StepKind::Message | StepKind::Finish | StepKind::Compaction | StepKind::Error
    ) || update.run_command.is_some()
        || update.view_file.is_some()
        || update.edit_file.is_some()
        || update.create_file.is_some()
        || update.list_directory.is_some()
        || update.search_directory.is_some()
        || update.find_file.is_some()
        || update.read_url_content.is_some()
        || update.search_web.is_some()
        || update.mcp_tool.is_some()
        || update.custom_tool.is_some()
        || update.invoke_subagent.is_some()
        || update.generate_image.is_some()
        || update.skill_lookup.is_some()
        || update.run_workflow.is_some()
}

fn validate_cascade_id(expected: &str, actual: Option<&str>) -> Result<(), String> {
    if actual == Some(expected) {
        Ok(())
    } else {
        Err(
            "Antigravity returned a missing or different conversation id; input was not sent"
                .into(),
        )
    }
}

// Leave room inside the agent's eight-second graceful-stop deadline. A stuck
// harness must not prevent shutdown or make a failed flush look successful.
async fn bounded_shutdown<F, E>(future: F, timeout: Duration) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result.map_err(|error| format!("Antigravity shutdown failed: {error}")),
        Err(_) => {
            Err("Antigravity shutdown timed out; conversation persistence is unconfirmed".into())
        }
    }
}

async fn shutdown_client(client: RawClient, event_tx: &mpsc::UnboundedSender<IoEvent>) -> bool {
    match bounded_shutdown(client.shutdown(), Duration::from_secs(5)).await {
        Ok(()) => true,
        Err(message) => {
            emit_error(event_tx, message);
            false
        }
    }
}

fn append_after_existing(
    existing: &mut VecDeque<PendingInput>,
    incoming: &mut VecDeque<PendingInput>,
) {
    existing.append(incoming);
}

async fn handle_step_update(
    update: StepUpdate,
    assembler: &mut StepAssembler,
    reply_routes: &mut HashSet<(String, u32)>,
    client: &mut RawClient,
    turn_tracker: &mut TurnTracker,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) -> Option<Step> {
    let mut step = assembler.ingest(update);
    let reply = route_reply(&mut step, reply_routes, event_tx);
    if step.text().is_some() && step.user_facing_text().is_some() {
        turn_tracker.record_content_frame(Instant::now());
    }
    if !matches!(
        step.kind,
        StepKind::Message | StepKind::Finish | StepKind::Compaction | StepKind::Error
    ) {
        turn_tracker.record_tool_call();
    }
    if step.kind == StepKind::QuestionsRequest {
        let response = UserQuestionsResponse {
            cancelled: Some(true),
            trajectory_id: Some(step.trajectory_id.clone()),
            step_index: Some(step.step_index),
            ..Default::default()
        };
        let _ = client
            .send(&InputEvent {
                question_response: Some(response),
                ..Default::default()
            })
            .await;
    }
    if step.kind == StepKind::ToolConfirmationRequest {
        let confirmation = ToolConfirmation {
            trajectory_id: Some(step.trajectory_id.clone()),
            step_index: Some(step.step_index),
            accepted: Some(false),
        };
        let _ = client
            .send(&InputEvent {
                tool_confirmation: Some(confirmation),
                ..Default::default()
            })
            .await;
    }
    if reply && !step.is_final() {
        emit_live_reply(event_tx, &step, &step.text);
        return Some(step);
    }
    let kind = format!("{:?}", step.kind);
    let state = step.state.as_str().to_string();
    let source = step.source.as_str().to_string();
    let target = step.target.as_str().to_string();
    let is_main = assembler.is_main(&step.trajectory_id);
    let is_final = step.is_final();
    emit_antigravity_event(
        event_tx,
        value_or_null(AntigravityStepEvent {
            frame_type: "antigravity_event",
            event: "step_update",
            trajectory_id: step.trajectory_id.clone(),
            step_index: step.step_index,
            step_kind: kind,
            state,
            source,
            target,
            is_main,
            is_final,
            text: step.text.clone(),
            text_delta: if reply {
                String::new()
            } else {
                step.text_delta.clone()
            },
            thinking: step.thinking.clone(),
            error_message: step.error_message.clone(),
            update: if reply {
                StepUpdate {
                    text_delta: None,
                    ..step.update.clone()
                }
            } else {
                step.update.clone()
            },
        }),
    );
    Some(step)
}

/// Sparse snapshots inherit the route of a previously observed public reply.
/// Never promote accumulated text from a different route into a live reply.
fn route_reply(
    step: &mut Step,
    routes: &mut HashSet<(String, u32)>,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) -> bool {
    if step.trajectory_id.is_empty()
        || step.trajectory_id.len() > 512
        || step.update.step_index.is_none()
    {
        return false;
    }
    let key = (step.trajectory_id.clone(), step.step_index);
    let known = routes.contains(&key);
    let public = step.kind == StepKind::Message
        && step.error_message.is_none()
        && step
            .update
            .source
            .as_ref()
            .map_or(known, |source| *source == StepUpdateSource::Model)
        && step
            .update
            .target
            .as_ref()
            .map_or(known, |target| *target == StepUpdateTarget::User);
    if !public {
        if routes.remove(&key) {
            emit_live_reply(event_tx, step, "");
        }
        return false;
    }
    if !known
        && step.update.text.as_deref() != Some(step.text.as_str())
        && step.text != step.text_delta
    {
        return false;
    }
    if step.is_final() {
        routes.remove(&key);
    } else if !known {
        if routes.len() >= LIVE_PREVIEW_ITEMS {
            return false;
        }
        routes.insert(key);
    }
    step.source = StepUpdateSource::Model;
    step.target = StepUpdateTarget::User;
    true
}

fn emit_live_reply(event_tx: &mpsc::UnboundedSender<IoEvent>, step: &Step, text: &str) {
    let text = text[..text.floor_char_boundary(LIVE_PREVIEW_BYTES)].to_owned();
    let payload = LivePreview {
        key: LivePreviewKey {
            turn: step.trajectory_id.clone(),
            item: step.step_index.to_string(),
            part: i64::from(step.step_index),
            kind: LivePreviewKind::AntigravityReply,
        },
        text,
    }
    .into_payload();
    let _ = event_tx.send(IoEvent::Classified(session_lib::AgentOutput::Ephemeral(
        payload,
    )));
}

fn build_harness_options(config: &SessionConfig, model: &str) -> Result<HarnessOptions, String> {
    let storage_dir = storage_dir(config.session_id);
    std::fs::create_dir_all(&storage_dir).map_err(|e| {
        format!(
            "Failed to create Antigravity storage directory {}: {e}",
            storage_dir.display()
        )
    })?;

    let mut options = HarnessOptions::new()
        .storage_directory(&storage_dir)
        .app_data_dir(storage_dir.join("app-data"))
        .workspace(&config.working_directory)
        .cascade_id(config.session_id.to_string())
        .env("PORTAL_SESSION_ID", config.session_id.to_string())
        .harness_side_tools(HarnessSideTools {
            file_edit: Some(FileEditToolConfig {
                enabled: Some(true),
            }),
            write_to_file: Some(WriteToFileToolConfig {
                enabled: Some(true),
            }),
            run_command: Some(RunCommandToolConfig {
                enabled: Some(true),
                ..Default::default()
            }),
            ..HarnessSideTools::read_only()
        })
        .policy(PolicyConfig {
            workspace_containment: Some(PolicyConfigWorkspaceContainment::Enabled),
            ..Default::default()
        });

    for (key, value) in config.portal_environment() {
        options = options.env(key, value);
    }

    options = match credentials_model(model) {
        Some(model_builder) => options.model(model_builder),
        None => {
            return Err(
                "Antigravity needs GEMINI_API_KEY or ANTIGRAVITY_VERTEX_PROJECT/ANTIGRAVITY_VERTEX_LOCATION"
                    .to_string(),
            )
        }
    };

    Ok(options)
}

fn credentials_model(model: &str) -> Option<ModelBuilder> {
    if let Ok(key) = std::env::var("GEMINI_API_KEY") {
        if shared::strings::is_non_blank(&key) {
            return Some(ModelBuilder::gemini(model, key));
        }
    }

    let project = std::env::var("ANTIGRAVITY_VERTEX_PROJECT").ok()?;
    let location = std::env::var("ANTIGRAVITY_VERTEX_LOCATION").ok()?;
    if shared::strings::is_non_blank(&project) && shared::strings::is_non_blank(&location) {
        Some(ModelBuilder::vertex(model, project, location))
    } else {
        None
    }
}

fn selected_model(config: &SessionConfig) -> String {
    if let Some(model) = model_arg(&config.extra_args) {
        return model;
    }
    std::env::var("ANTIGRAVITY_MODEL")
        .ok()
        .filter(|m| shared::strings::is_non_blank(m))
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

fn model_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--model" {
            return it
                .next()
                .filter(|value| shared::strings::is_non_blank(value))
                .cloned();
        }
        if let Some(value) = arg.strip_prefix("--model=") {
            if shared::strings::is_non_blank(value) {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn storage_dir(session_id: uuid::Uuid) -> PathBuf {
    session_lib::paths::config_dir()
        .join("antigravity")
        .join("sessions")
        .join(session_id.to_string())
}

fn warm_assembler(assembler: &mut StepAssembler, client: &RawClient) {
    for update in client.initialize_response().history.iter().cloned() {
        assembler.ingest(update);
    }
}

fn emit_user_input_display(
    prompt: &str,
    display_event: Option<Box<serde_json::Value>>,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) {
    if display_event.is_none() && prompt.starts_with("<system-reminder>") {
        return;
    }
    let value = match display_event {
        Some(event) => *event,
        None => serde_json::from_str(&LocalFrame::user(prompt).to_json()).unwrap_or_else(|_| {
            value_or_null(LocalUserFallback {
                frame_type: "user",
                content: prompt,
            })
        }),
    };
    let _ = event_tx.send(IoEvent::RawOutput(value));
}

fn fail_delivery(delivered: Delivery, message: &str) {
    if let Some(delivered) = delivered {
        let _ = delivered.send(Err(message.to_string().into()));
    }
}

fn emit_error(event_tx: &mpsc::UnboundedSender<IoEvent>, message: String) {
    let value =
        serde_json::from_str(&LocalFrame::error(message.clone()).to_json()).unwrap_or_else(|_| {
            value_or_null(LocalErrorFallback {
                frame_type: "error",
                message,
            })
        });
    let _ = event_tx.send(IoEvent::RawOutput(value));
}

fn emit_antigravity_event(event_tx: &mpsc::UnboundedSender<IoEvent>, value: serde_json::Value) {
    let _ = event_tx.send(IoEvent::RawOutput(value));
}

fn value_or_null<T: Serialize>(payload: T) -> serde_json::Value {
    serde_json::to_value(payload).unwrap_or(serde_json::Value::Null)
}

#[derive(Serialize)]
struct AntigravityTrajectoryEvent {
    #[serde(rename = "type")]
    frame_type: &'static str,
    event: &'static str,
    trajectory_id: Option<String>,
    state: Option<String>,
    is_main: bool,
    error: Option<String>,
    error_code: Option<String>,
    stop_reason: Option<String>,
}

#[derive(Serialize)]
struct AntigravityTurnCompleted {
    #[serde(rename = "type")]
    frame_type: &'static str,
    model: String,
    stop_reason: Option<String>,
    is_error: bool,
    /// The turn's reasoning tokens, when the provider reported any. The
    /// transcript shows it on the turn's thinking; steps carry no count.
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_tokens: Option<u64>,
}

/// Reasoning tokens spent in this turn. `UsageUpdate.total` is a cumulative
/// conversation counter, so the latest sample minus the initialized baseline
/// is the turn's count; samples are never summed. A missing baseline counts
/// as zero only for a `new_conversation` (initialize returned no history): a
/// resumed conversation without one has an unknown lifetime count, so its
/// turn is not attributable. `None` too when the provider reported no
/// thoughts count or the counter went backwards.
fn turn_thinking_tokens(
    latest: Option<&UsageMetadata>,
    baseline: Option<&UsageMetadata>,
    new_conversation: bool,
) -> Option<u64> {
    let end = latest?.thoughts_token_count?;
    let start = match baseline.and_then(|usage| usage.thoughts_token_count) {
        Some(start) => start,
        None if new_conversation => 0,
        None => return None,
    };
    end.checked_sub(start)
}

#[derive(Serialize)]
struct AntigravityStepEvent {
    #[serde(rename = "type")]
    frame_type: &'static str,
    event: &'static str,
    trajectory_id: String,
    step_index: u32,
    step_kind: String,
    state: String,
    source: String,
    target: String,
    is_main: bool,
    is_final: bool,
    text: String,
    text_delta: String,
    thinking: String,
    error_message: Option<String>,
    update: StepUpdate,
}

#[derive(Serialize)]
struct LocalUserFallback<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct LocalErrorFallback {
    #[serde(rename = "type")]
    frame_type: &'static str,
    message: String,
}

fn finalize_turn_metrics(
    turn_tracker: &mut TurnTracker,
    model: &str,
    usage: Option<&UsageMetadata>,
    baseline: Option<&UsageMetadata>,
    stop_reason: Option<String>,
    is_error: bool,
    event_tx: &mpsc::UnboundedSender<IoEvent>,
) {
    let usage = usage.cloned().unwrap_or_default();
    // UsageUpdate.total and initialize.cumulative_usage are conversation
    // counters, not a model-call context snapshot. Subtract the initialized
    // baseline once per driver turn; missing/reset counters cannot be inferred.
    let delta = |end: Option<u64>, start: Option<u64>| {
        i64_from_u64(end.and_then(|end| end.checked_sub(start.unwrap_or(0))))
    };
    let initial = baseline.cloned().unwrap_or_default();
    let input_tokens = delta(usage.prompt_token_count, initial.prompt_token_count);
    let cache_read_tokens = delta(
        usage.cached_content_token_count,
        initial.cached_content_token_count,
    );
    let output_tokens = delta(usage.candidates_token_count, initial.candidates_token_count);
    let thinking_tokens = delta(usage.thoughts_token_count, initial.thoughts_token_count);
    let outcome = TurnOutcome {
        agent_type: shared::AgentType::Antigravity,
        model: Some(model.to_string()),
        service_tier: usage.service_tier,
        input_tokens,
        output_tokens,
        cache_creation_tokens: 0,
        cache_read_tokens,
        thinking_tokens,
        subagent_tokens: 0,
        context_snapshot_tokens: None,
        stop_reason,
        is_error,
        total_cost_usd: None,
        model_context_window: None,
    };
    if let Some(metrics) = turn_tracker.finalize(Instant::now(), chrono::Utc::now(), outcome) {
        if metrics.has_known_model() {
            let _ = event_tx.send(IoEvent::TurnMetricsReady(Box::new(metrics)));
        }
    }
}

fn i64_from_u64(value: Option<u64>) -> i64 {
    value.unwrap_or_default().min(i64::MAX as u64) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use antigravity_codes::protocol::InitializeConversationResponse;

    #[test]
    fn resumed_cumulative_usage_reports_only_this_turn_and_never_a_context_gauge() {
        let mut tracker = TurnTracker::new(uuid::Uuid::new_v4());
        tracker.start(Instant::now(), chrono::Utc::now());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let baseline = UsageMetadata {
            prompt_token_count: Some(10_000),
            candidates_token_count: Some(200),
            cached_content_token_count: Some(3000),
            thoughts_token_count: Some(50),
            ..Default::default()
        };
        let final_usage = UsageMetadata {
            prompt_token_count: Some(12_000),
            candidates_token_count: Some(250),
            cached_content_token_count: Some(3500),
            thoughts_token_count: Some(60),
            ..Default::default()
        };
        finalize_turn_metrics(
            &mut tracker,
            DEFAULT_MODEL,
            Some(&final_usage),
            Some(&baseline),
            None,
            false,
            &tx,
        );
        let IoEvent::TurnMetricsReady(metrics) = rx.try_recv().unwrap() else {
            panic!("metrics")
        };
        assert_eq!(metrics.input_tokens, 2000);
        assert_eq!(metrics.output_tokens, 50);
        assert_eq!(metrics.cache_read_tokens, 500);
        assert_eq!(metrics.thinking_tokens, 10);
        assert_eq!(metrics.context_snapshot_tokens, None);
    }

    #[test]
    fn cascade_identity_must_match_before_sending_input() {
        assert!(validate_cascade_id("expected", Some("expected")).is_ok());
        assert!(validate_cascade_id("expected", Some("other")).is_err());
        assert!(validate_cascade_id("expected", None).is_err());
    }

    #[tokio::test]
    async fn shutdown_reports_failures_and_bounds_a_stalled_harness() {
        assert!(
            bounded_shutdown(async { Ok::<_, String>(()) }, Duration::from_secs(1))
                .await
                .is_ok()
        );
        assert!(bounded_shutdown(
            async { Err::<(), _>("flush failed") },
            Duration::from_secs(1)
        )
        .await
        .unwrap_err()
        .contains("flush failed"));
        assert!(
            bounded_shutdown(std::future::pending::<Result<(), String>>(), Duration::ZERO)
                .await
                .unwrap_err()
                .contains("timed out")
        );
    }

    #[test]
    fn model_arg_accepts_space_and_equals_forms() {
        assert_eq!(
            model_arg(&["--model".into(), "gemini-2.5-flash".into()]).as_deref(),
            Some("gemini-2.5-flash")
        );
        assert_eq!(
            model_arg(&["--model=gemini-2.5-pro".into()]).as_deref(),
            Some("gemini-2.5-pro")
        );
    }

    #[test]
    fn storage_dir_is_session_scoped() {
        let id = uuid::Uuid::new_v4();
        let path = storage_dir(id);
        assert!(path.ends_with(id.to_string()));
        assert!(path.to_string_lossy().contains("antigravity"));
    }

    #[test]
    fn reply_preview_uses_cumulative_text_and_sparse_final_keeps_its_route() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut assembler = StepAssembler::new(Some("trajectory".into()));
        let mut routes = HashSet::new();
        let update = || StepUpdate {
            trajectory_id: Some("trajectory".into()),
            step_index: Some(7),
            ..Default::default()
        };

        let mut first = assembler.ingest(StepUpdate {
            state: Some(StepUpdateState::Active),
            source: Some(StepUpdateSource::Model),
            target: Some(StepUpdateTarget::User),
            text_delta: Some("one".into()),
            ..update()
        });
        assert!(route_reply(&mut first, &mut routes, &tx));
        let mut cumulative = assembler.ingest(StepUpdate {
            state: Some(StepUpdateState::Active),
            text_delta: Some(" two".into()),
            text: Some("one two".into()),
            ..update()
        });
        assert!(route_reply(&mut cumulative, &mut routes, &tx));
        emit_live_reply(&tx, &cumulative, &cumulative.text);
        let IoEvent::Classified(session_lib::AgentOutput::Ephemeral(payload)) =
            rx.try_recv().unwrap()
        else {
            panic!("expected a live reply snapshot");
        };
        let snapshot = LivePreview::from_payload(&payload).unwrap();
        assert_eq!(snapshot.key.turn, "trajectory");
        assert_eq!(snapshot.key.part, 7);
        assert_eq!(snapshot.text, "one two");

        let mut final_step = assembler.ingest(StepUpdate {
            state: Some(StepUpdateState::Done),
            text: Some("settled".into()),
            ..update()
        });
        assert!(route_reply(&mut final_step, &mut routes, &tx));
        assert_eq!(final_step.user_facing_text(), Some("settled"));
        assert!(routes.is_empty());
    }

    #[test]
    fn a_user_route_cannot_promote_prior_model_only_text() {
        let (tx, _) = mpsc::unbounded_channel();
        let mut assembler = StepAssembler::new(Some("trajectory".into()));
        let mut routes = HashSet::new();
        let update = || StepUpdate {
            trajectory_id: Some("trajectory".into()),
            step_index: Some(7),
            state: Some(StepUpdateState::Active),
            source: Some(StepUpdateSource::Model),
            ..Default::default()
        };
        let mut private = assembler.ingest(StepUpdate {
            target: Some(StepUpdateTarget::Model),
            text_delta: Some("model-only text".into()),
            ..update()
        });
        assert!(!route_reply(&mut private, &mut routes, &tx));
        let mut changed = assembler.ingest(StepUpdate {
            target: Some(StepUpdateTarget::User),
            text_delta: Some("visible".into()),
            ..update()
        });
        assert!(!route_reply(&mut changed, &mut routes, &tx));
    }

    #[test]
    fn history_is_warmed_without_creating_visible_events() {
        let history = vec![StepUpdate {
            trajectory_id: Some("main".into()),
            step_index: Some(0),
            state: Some(StepUpdateState::Done),
            text: Some("already persisted".into()),
            ..Default::default()
        }];
        let mut assembler = StepAssembler::new(Some("main".into()));
        for update in history {
            assembler.ingest(update);
        }

        let step = assembler.ingest(StepUpdate {
            trajectory_id: Some("main".into()),
            step_index: Some(1),
            state: Some(StepUpdateState::Active),
            text_delta: Some("new".into()),
            ..Default::default()
        });
        assert_eq!(step.text, "new");
        assert_eq!(assembler.main_trajectory(), Some("main"));
    }

    #[test]
    fn mid_turn_inputs_do_not_jump_existing_queue() {
        let mut existing = VecDeque::from([pending_text("second")]);
        let mut incoming = VecDeque::from([pending_text("third")]);

        append_after_existing(&mut existing, &mut incoming);

        let labels: Vec<_> = existing.into_iter().map(|pending| pending.text).collect();
        assert_eq!(labels, ["second", "third"]);
        assert!(incoming.is_empty());
    }

    fn fixture_frames(fixture: &str) -> Vec<serde_json::Value> {
        let value: serde_json::Value = serde_json::from_str(fixture).unwrap();
        value
            .get("frames")
            .unwrap_or(&value)
            .as_array()
            .unwrap()
            .clone()
    }

    /// Replay adapter frames through the SDK assembler and [`TurnVerdict`]
    /// the way the turn loop does.
    fn replay_verdict(frames: &[serde_json::Value], main: &str) -> TurnVerdict {
        let mut assembler = StepAssembler::new(Some(main.into()));
        let mut verdict = TurnVerdict::default();
        for frame in frames {
            match frame["event"].as_str() {
                Some("step_update") => {
                    let update: StepUpdate =
                        serde_json::from_value(frame["update"].clone()).unwrap();
                    let step = assembler.ingest(update);
                    assert_eq!(format!("{:?}", step.kind), frame["step_kind"], "{frame}");
                    verdict.record_step(&step, assembler.main_trajectory());
                }
                Some("trajectory_state_update") => {
                    let update: TrajectoryStateUpdate =
                        serde_json::from_value(frame.clone()).unwrap();
                    let id = update.trajectory_id.as_deref().unwrap_or_default();
                    if assembler.is_main(id) && verdict.record_main_trajectory(&update) {
                        break;
                    }
                }
                _ => {}
            }
        }
        verdict
    }

    /// The turn metrics and the terminal frame [`emit_turn_end`] reports.
    fn turn_end(verdict: TurnVerdict) -> (shared::TurnMetrics, serde_json::Value) {
        let mut tracker = TurnTracker::new(uuid::Uuid::new_v4());
        tracker.start(Instant::now(), chrono::Utc::now());
        let (tx, mut rx) = mpsc::unbounded_channel();
        emit_turn_end(
            &mut tracker,
            DEFAULT_MODEL.into(),
            None,
            None,
            true,
            verdict,
            &tx,
        );
        let Ok(IoEvent::TurnMetricsReady(metrics)) = rx.try_recv() else {
            panic!("metrics first");
        };
        let Ok(IoEvent::RawOutput(frame)) = rx.try_recv() else {
            panic!("terminal frame second");
        };
        (*metrics, frame)
    }

    const MAIN: &str = "34496d539a0d82c89acaa1a6020e2158";
    const ERROR_TURN: &str = "249a20d17003c7fbc1ddde3efa9e773e";
    const RECOVERED: &str = include_str!(
        "../../shared/tests/fixtures/provider_frames/antigravity/recovered_tool_failure.json"
    );
    const ERRORS: &str =
        include_str!("../../shared/tests/fixtures/provider_frames/antigravity/errors.json");

    #[test]
    fn a_recovered_tool_failure_and_a_subagent_error_do_not_fail_the_turn() {
        let verdict = replay_verdict(&fixture_frames(RECOVERED), MAIN);
        assert!(!verdict.is_error);
        assert_eq!(verdict.stop_reason.as_deref(), Some("STOP_REASON_END_TURN"));
        let (metrics, frame) = turn_end(verdict);
        assert!(!metrics.is_error);
        assert_eq!(frame["is_error"], false);
        assert_eq!(frame["stop_reason"], "STOP_REASON_END_TURN");
        assert_eq!(metrics.stop_reason.as_deref(), Some("STOP_REASON_END_TURN"));
    }

    /// A step update frame as the adapter emits it, classified by `kind`.
    fn step_frame(kind: &str, update: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "event": "step_update", "step_kind": kind, "update": update })
    }

    fn main_end_turn() -> serde_json::Value {
        serde_json::json!({
            "event": "trajectory_state_update",
            "trajectory_id": MAIN,
            "state": "STATE_FULLY_IDLE",
            "stop_reason": "STOP_REASON_END_TURN",
        })
    }

    #[test]
    fn a_sparse_terminal_update_of_a_known_call_does_not_fail_the_turn() {
        let active = step_frame(
            "ViewFile",
            serde_json::json!({
                "trajectoryId": MAIN, "stepIndex": 3, "state": "STATE_ACTIVE",
                "viewFile": { "absolutePathUri": "file:///repo/missing.rs" },
            }),
        );
        let sparse_message = step_frame(
            "Message",
            serde_json::json!({
                "trajectoryId": MAIN, "stepIndex": 3, "state": "STATE_ERROR",
                "errorMessage": "no such file",
            }),
        );
        let sparse_error = step_frame(
            "Error",
            serde_json::json!({
                "trajectoryId": MAIN, "stepIndex": 3, "state": "STATE_ERROR",
                "error": { "errorMessage": "no such file" },
            }),
        );
        let bare_state = step_frame(
            "Message",
            serde_json::json!({ "trajectoryId": MAIN, "stepIndex": 3, "state": "STATE_ERROR" }),
        );
        for terminal in [sparse_message, sparse_error, bare_state] {
            let frames = [active.clone(), terminal.clone(), main_end_turn()];
            let verdict = replay_verdict(&frames, MAIN);
            assert!(!verdict.is_error, "{terminal}");
            assert_eq!(verdict.stop_reason.as_deref(), Some("STOP_REASON_END_TURN"));
        }
    }

    #[test]
    fn an_unkeyed_or_unassociated_main_error_still_fails_the_turn() {
        // A call at step zero of the main trajectory must not lend its
        // identity to an error that carries no step index or trajectory id,
        // which the assembler would otherwise default to the same key.
        let call = step_frame(
            "RunCommand",
            serde_json::json!({
                "trajectoryId": MAIN, "stepIndex": 0, "state": "STATE_ACTIVE",
                "runCommand": { "commandLine": "cargo test" },
            }),
        );
        let unkeyed = step_frame(
            "Message",
            serde_json::json!({ "state": "STATE_ERROR", "errorMessage": "quota exceeded" }),
        );
        let verdict = replay_verdict(&[call, unkeyed], MAIN);
        assert!(verdict.is_error);
        assert_eq!(verdict.stop_reason.as_deref(), Some("step_error"));

        // An error state alone, with neither optional diagnostic, on a main
        // step that was never a call.
        let bare_state = step_frame(
            "Message",
            serde_json::json!({ "trajectoryId": MAIN, "stepIndex": 5, "state": "STATE_ERROR" }),
        );
        let verdict = replay_verdict(&[bare_state, main_end_turn()], MAIN);
        assert!(verdict.is_error);

        // A direct tool payload is the call's own outcome even unkeyed.
        let unkeyed_call = step_frame(
            "Error",
            serde_json::json!({
                "state": "STATE_ERROR",
                "error": { "errorMessage": "exit 1" },
                "runCommand": { "commandLine": "false", "exitCode": 1 },
            }),
        );
        let verdict = replay_verdict(&[unkeyed_call, main_end_turn()], MAIN);
        assert!(!verdict.is_error);
    }

    #[test]
    fn a_main_conversation_error_fails_the_turn_in_metrics_and_frame_alike() {
        let errors = fixture_frames(ERRORS);
        // The live API-key capture: its error step (003) and the main
        // trajectory's own error (004) together, and each on its own.
        for (frames, reason) in [
            (
                vec![errors[0].clone(), errors[1].clone(), errors[2].clone()],
                "step_error",
            ),
            (vec![errors[0].clone(), errors[1].clone()], "step_error"),
            (
                vec![errors[0].clone(), errors[2].clone()],
                "trajectory_error",
            ),
        ] {
            let verdict = replay_verdict(&frames, ERROR_TURN);
            assert!(verdict.is_error, "{frames:#?}");
            assert_eq!(verdict.stop_reason.as_deref(), Some(reason));
            let (metrics, frame) = turn_end(verdict);
            assert!(metrics.is_error);
            assert_eq!(frame["is_error"], true);
            assert_eq!(frame["stop_reason"], reason);
        }
        let trajectory_only = TrajectoryStateUpdate {
            error_code: Some("RESOURCE_EXHAUSTED".into()),
            ..Default::default()
        };
        assert!(trajectory_failed(&trajectory_only));
        assert!(!trajectory_failed(&TrajectoryStateUpdate {
            error: Some(" ".into()),
            ..Default::default()
        }));
        // A failed tool on its own trajectory is the call's outcome.
        let tool_error = &serde_json::from_str::<serde_json::Value>(ERRORS).unwrap()[4];
        let mut assembler = StepAssembler::new(Some("34496d539a0d82c89acaa1a6020e2158".into()));
        let step = assembler.ingest(serde_json::from_value(tool_error["update"].clone()).unwrap());
        assert!(!step_fails_turn(
            &step,
            assembler.main_trajectory(),
            is_tool_call(&step)
        ));
    }

    #[test]
    fn turn_thinking_tokens_come_from_the_latest_cumulative_sample() {
        let usage = |thoughts: Option<u64>, candidates: u64| UsageMetadata {
            thoughts_token_count: thoughts,
            candidates_token_count: Some(candidates),
            total_token_count: Some(10_000 + candidates),
            ..Default::default()
        };
        // The live 2xx capture's cumulative samples: 94 → 121 → 302. The
        // latest one is the turn, not their sum, nor a candidate/total count.
        let mut latest = None;
        for (thoughts, candidates) in [(94, 40), (121, 85), (302, 182)] {
            latest = Some(usage(Some(thoughts), candidates));
        }
        assert_eq!(turn_thinking_tokens(latest.as_ref(), None, true), Some(302));
        let baseline = usage(Some(100), 50);
        assert_eq!(
            turn_thinking_tokens(latest.as_ref(), Some(&baseline), false),
            Some(202)
        );
        // Unreported or reset counters give no count rather than a guess.
        assert_eq!(turn_thinking_tokens(None, None, true), None);
        assert_eq!(
            turn_thinking_tokens(Some(&usage(None, 182)), None, true),
            None
        );
        assert_eq!(
            turn_thinking_tokens(Some(&usage(Some(50), 182)), Some(&baseline), false),
            None
        );
    }

    #[test]
    fn an_unmeasured_resume_has_no_turn_thinking_count() {
        let latest = UsageMetadata {
            thoughts_token_count: Some(302),
            ..Default::default()
        };
        let no_thoughts_baseline = UsageMetadata {
            prompt_token_count: Some(3884),
            ..Default::default()
        };
        // A new conversation starts from zero, with or without a baseline.
        assert_eq!(turn_thinking_tokens(Some(&latest), None, true), Some(302));
        assert_eq!(
            turn_thinking_tokens(Some(&latest), Some(&no_thoughts_baseline), true),
            Some(302)
        );
        // A resume whose lifetime counter is unknown cannot be attributed.
        assert_eq!(turn_thinking_tokens(Some(&latest), None, false), None);
        assert_eq!(
            turn_thinking_tokens(Some(&latest), Some(&no_thoughts_baseline), false),
            None
        );
    }

    #[test]
    fn turn_completed_frame_omits_an_unreported_thinking_count() {
        let frame = |thinking_tokens| {
            serde_json::to_value(AntigravityTurnCompleted {
                frame_type: "antigravity_turn_completed",
                model: DEFAULT_MODEL.into(),
                stop_reason: None,
                is_error: false,
                thinking_tokens,
            })
            .unwrap()
        };
        assert_eq!(frame(Some(302))["thinking_tokens"], 302);
        assert!(frame(None).get("thinking_tokens").is_none());
    }

    #[test]
    fn usage_maps_to_metrics_without_double_counting_cached_input() {
        let mut tracker = TurnTracker::new(uuid::Uuid::new_v4());
        tracker.start(Instant::now(), chrono::Utc::now());
        let (tx, mut rx) = mpsc::unbounded_channel();
        finalize_turn_metrics(
            &mut tracker,
            DEFAULT_MODEL,
            Some(&UsageMetadata {
                prompt_token_count: Some(100),
                cached_content_token_count: Some(30),
                candidates_token_count: Some(20),
                thoughts_token_count: Some(7),
                service_tier: Some("test-tier".into()),
                ..Default::default()
            }),
            None,
            Some("done".into()),
            false,
            &tx,
        );
        let Some(IoEvent::TurnMetricsReady(metrics)) = rx.try_recv().ok() else {
            panic!("metrics should be emitted");
        };
        assert_eq!(metrics.agent_type, shared::AgentType::Antigravity);
        assert_eq!(metrics.input_tokens, 100);
        assert_eq!(metrics.cache_read_tokens, 30);
        assert_eq!(metrics.output_tokens, 20);
        assert_eq!(metrics.thinking_tokens, 7);
        assert_eq!(metrics.context_snapshot_tokens, None);
    }

    #[test]
    fn harness_enables_workspace_edits_and_shell_commands() {
        let dir = tempfile::tempdir().unwrap();
        let config = SessionConfig {
            session_id: uuid::Uuid::new_v4(),
            working_directory: dir.path().to_path_buf(),
            extra_args: vec!["--model".into(), DEFAULT_MODEL.into()],
            ..Default::default()
        };
        std::env::set_var("GEMINI_API_KEY", "test-key");
        let options = build_harness_options(&config, DEFAULT_MODEL).unwrap();
        std::env::remove_var("GEMINI_API_KEY");
        let harness_config = options.config();
        assert_eq!(harness_config.workspaces.len(), 1);
        assert_eq!(
            harness_config
                .policy_config
                .as_ref()
                .and_then(|p| p.workspace_containment.clone()),
            Some(PolicyConfigWorkspaceContainment::Enabled)
        );
        let mut tools = harness_config.harness_side_tools.clone().unwrap();
        assert_eq!(tools.file_edit.take().unwrap().enabled, Some(true));
        assert_eq!(tools.write_to_file.take().unwrap().enabled, Some(true));
        let command = tools.run_command.take().unwrap();
        assert_eq!(command.enabled, Some(true));
        assert_eq!(command.enable_sandbox, None);
        assert_eq!(tools, HarnessSideTools::read_only());
    }

    #[test]
    fn initialize_response_history_shape_stays_expected() {
        let init = InitializeConversationResponse {
            cascade_id: Some("main".into()),
            history: vec![StepUpdate::default()],
            ..Default::default()
        };
        assert_eq!(init.cascade_id.as_deref(), Some("main"));
        assert_eq!(init.history.len(), 1);
    }

    fn pending_text(text: &str) -> PendingInput {
        PendingInput {
            text: text.to_string(),
            delivered: None,
            display_event: None,
        }
    }
}
