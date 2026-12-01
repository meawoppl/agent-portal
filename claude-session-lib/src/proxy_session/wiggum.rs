//! Wiggum mode: iterative autonomous loop that re-sends prompts until "DONE".

use std::sync::Arc;
use std::time::{Duration, Instant};

use claude_codes::ClaudeOutput;
use shared::{AgentType, ProxyToServer};
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use session_lib::agent::Agent;
use session_lib::output_buffer::PendingOutputBuffer;
use session_lib::session::Session;

use crate::io_task::automated_user_echo_value;

use super::git_metadata::{check_and_send_branch_update_if_branch_changed, GitMetadataState};
use super::{
    ack_portal_input, emit_input_failure, emit_input_progress, format_duration, truncate,
    ConnectionResult, PortalInput, SharedWsWrite,
};

/// Maximum iterations for wiggum mode before auto-stopping
const WIGGUM_MAX_ITERATIONS: u32 = 50;

/// The instruction suffix appended to every wiggum iteration's prompt. Its
/// exact wording drives DONE-loop detection, and the activation card quotes
/// it so the transcript shows what framing was applied (the agent-side echo
/// deliberately shows only the user's original text — see
/// `automated_user_echo_value` use below).
const WIGGUM_FRAMING: &str = "Take action on the directions above until fully complete. If complete, respond only with DONE.";

/// Build the wiggum loop prompt sent to the agent: the original user prompt
/// plus the instruction suffix whose exact wording drives DONE-loop detection.
pub fn wiggum_prompt(original: &str) -> String {
    format!("{original}\n\n{WIGGUM_FRAMING}")
}

/// Push a wiggum status card into the durable output buffer and send it to
/// the backend as sequenced output. `Err(())` means the WS send failed —
/// callers on the hot loop treat that as a disconnect; advisory callers log
/// and continue.
async fn send_wiggum_portal(
    ws_write: &SharedWsWrite,
    output_buffer: &Arc<Mutex<PendingOutputBuffer>>,
    agent_type: AgentType,
    text: String,
) -> Result<(), ()> {
    let portal_content = shared::PortalMessage::text(text).to_json();
    let seq = {
        let mut buf = output_buffer.lock().await;
        buf.push(portal_content.clone())
    };
    let msg = ProxyToServer::SequencedOutput {
        seq,
        content: portal_content,
        agent_type,
    };
    let mut ws = ws_write.lock().await;
    ws.send(msg).await.map_err(|_| ())
}

/// Wiggum mode state
#[derive(Debug, Clone)]
pub struct WiggumState {
    /// Original user prompt (before modification)
    pub original_prompt: String,
    /// Current iteration count
    pub iteration: u32,
    /// When the current loop iteration started
    pub loop_start: Instant,
    /// Durations of the last N loop iterations (most recent last)
    pub loop_durations: Vec<Duration>,
}

/// Wiggum-activation arm of the proxy connection loop (#1165 item 3).
///
/// Extracted from the `run_main_loop` `select!` so the god-loop reads as thin
/// dispatch (parallels [`session_lib::proxy_session::input_delivery::handle_input`]).
/// Sets [`WiggumState`] atomically with sending the first iteration's prompt,
/// emitting the [`InputDeliveryStage`](shared::InputDeliveryStage) progress
/// events (#939) along the way. Returns `Some(ConnectionResult)` to end the
/// connection (agent exited), or `None` to continue the loop.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_wiggum_activation<A: Agent>(
    ws_write: &SharedWsWrite,
    session_id: Uuid,
    working_directory: &str,
    git_metadata: &GitMetadataState,
    wiggum_state: &mut Option<WiggumState>,
    reminder_pending: &std::sync::atomic::AtomicBool,
    output_buffer: &Arc<Mutex<PendingOutputBuffer>>,
    agent_type: AgentType,
    claude_session: &mut Session<A>,
    wiggum_input: PortalInput,
) -> Option<ConnectionResult> {
    info!(
        "Wiggum mode activated with prompt: {}",
        truncate(&wiggum_input.text, 60)
    );
    // Make the loop framing visible: since #1284 the transcript echo shows
    // only the user's original text, so without this card nothing indicates
    // wiggum engaged or what instructions were appended (the pre-#1284
    // signal was the CLI echoing the full framed prompt).
    if send_wiggum_portal(
        ws_write,
        output_buffer,
        agent_type,
        format!(
            "**Wiggum** loop engaged (max {WIGGUM_MAX_ITERATIONS} iterations). \
             Each iteration appends:\n\n> {WIGGUM_FRAMING}"
        ),
    )
    .await
    .is_err()
    {
        // Advisory card only — the loop itself still runs; the durable
        // buffer holds the card for replay on reconnect.
        warn!("Failed to send wiggum activation portal message");
    }
    check_and_send_branch_update_if_branch_changed(
        ws_write,
        session_id,
        working_directory,
        git_metadata,
    )
    .await;
    emit_input_progress(
        ws_write,
        session_id,
        wiggum_input.client_msg_id,
        shared::InputDeliveryStage::ProxyReceived,
    )
    .await;
    let original_prompt = wiggum_input.text.clone();
    // Wiggum is the other way a user input reaches the agent, so it claims the
    // session-start reminder too (see `fold_session_start_reminder`). The
    // display event is already the user's own prompt, so it survives.
    let recovery_inbox = claude_session.recovery_context().clone();
    let recovery = recovery_inbox.claim();
    let carries_recovery = recovery.is_some();
    let inject_reminder = reminder_pending.swap(false, std::sync::atomic::Ordering::SeqCst);
    let (prompt, display_event) = {
        let framed = wiggum_prompt(&original_prompt);
        let display = automated_user_echo_value(original_prompt.clone(), session_id);
        if inject_reminder || carries_recovery {
            let mut context = claude_session
                .config()
                .plugin_skill_reminder
                .clone()
                .unwrap_or_default();
            if let Some(recovery) = recovery {
                if !context.is_empty() {
                    context.push_str("\n\n");
                }
                context.push_str(&recovery);
            }
            let (text, display) = super::portal_reminder::fold_session_start_reminder(
                framed,
                Some(display),
                Some(&context),
                |text| automated_user_echo_value(text.to_string(), session_id),
            );
            (
                text,
                display.unwrap_or_else(|| {
                    automated_user_echo_value(original_prompt.clone(), session_id)
                }),
            )
        } else {
            (framed, display)
        }
    };
    *wiggum_state = Some(WiggumState {
        original_prompt,
        iteration: 1,
        loop_start: Instant::now(),
        loop_durations: Vec::new(),
    });
    if let Err(e) = claude_session
        .send_input_with_display_and_effort(
            serde_json::Value::String(prompt),
            Some(display_event),
            wiggum_input.reasoning_effort,
        )
        .await
    {
        if carries_recovery {
            recovery_inbox.settle(false);
        }
        if matches!(e, session_lib::error::SessionError::InputRejected(_)) {
            if inject_reminder {
                reminder_pending.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            *wiggum_state = None;
            emit_input_failure(
                ws_write,
                session_id,
                wiggum_input.client_msg_id,
                session_lib::proxy_session::input_delivery::AGENT_REJECTED,
            )
            .await;
            session_lib::proxy_session::reject_portal_input(ws_write, wiggum_input.ack).await;
            return None;
        }
        error!("Failed to send wiggum prompt to Claude: {}", e);
        emit_input_failure(
            ws_write,
            session_id,
            wiggum_input.client_msg_id,
            session_lib::proxy_session::input_delivery::AGENT_STOPPED,
        )
        .await;
        return Some(ConnectionResult::AgentExited);
    }
    if carries_recovery {
        recovery_inbox.settle(true);
    }
    emit_input_progress(
        ws_write,
        session_id,
        wiggum_input.client_msg_id,
        shared::InputDeliveryStage::AgentAccepted,
    )
    .await;
    ack_portal_input(ws_write, wiggum_input.ack).await;
    None
}

/// Handle a session event from session-lib, with wiggum loop support
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_event_with_wiggum<A: Agent>(
    event: Option<session_lib::SessionEvent>,
    session_id: Uuid,
    output_tx: &mpsc::UnboundedSender<serde_json::Value>,
    ws_write: &SharedWsWrite,
    connection_start: Instant,
    wiggum_state: &mut Option<WiggumState>,
    output_buffer: &Arc<Mutex<PendingOutputBuffer>>,
    claude_session: &mut Session<A>,
    agent_type: AgentType,
    reminder_pending: &std::sync::atomic::AtomicBool,
) -> Option<ConnectionResult> {
    use session_lib::SessionEvent;

    match event {
        Some(SessionEvent::RawOutput(ref value)) => {
            // Claude visible output now arrives as neutral raw JSON. Re-parse to
            // `ClaudeOutput` for the typed side-effects (wiggum DONE, compaction
            // reminder); malformed/non-Claude frames skip those and are
            // forwarded verbatim, never dropped.
            let Some(output) = super::parse_visible_claude_output(value) else {
                if output_tx.send(value.clone()).is_err() {
                    error!("Failed to forward Claude output");
                    return Some(ConnectionResult::Disconnected(connection_start.elapsed()));
                }
                return None;
            };

            // Check for wiggum completion before forwarding
            let should_continue_wiggum = if let ClaudeOutput::Result(ref result) = &output {
                if let Some(ref state) = wiggum_state {
                    // Check if Claude responded with "DONE"
                    let is_done = check_wiggum_done(result);
                    if is_done {
                        info!("Wiggum mode complete after {} iterations", state.iteration);
                        false
                    } else {
                        true // Continue the loop
                    }
                } else {
                    false
                }
            } else {
                false
            };

            // A compaction boundary resets the agent's context to a summary,
            // dropping the portal reminder. Re-arm it so the next real input
            // carries it, rather than sending it as a turn of its own.
            let is_compaction_boundary = match &output {
                ClaudeOutput::System(sys) => shared::is_compaction_boundary(sys),
                _ => false,
            };

            // Forward the output
            if output_tx.send(value.clone()).is_err() {
                error!("Failed to forward Claude output");
                return Some(ConnectionResult::Disconnected(connection_start.elapsed()));
            }

            if is_compaction_boundary {
                reminder_pending.store(true, std::sync::atomic::Ordering::SeqCst);
            }

            // Handle wiggum loop continuation
            if should_continue_wiggum {
                if let Some(ref mut state) = wiggum_state {
                    // Record the duration of the loop that just finished
                    let loop_duration = state.loop_start.elapsed();
                    state.loop_durations.push(loop_duration);
                    // Keep only the last 10
                    if state.loop_durations.len() > 10 {
                        state.loop_durations.remove(0);
                    }

                    state.iteration += 1;

                    // Check max iterations safety limit
                    if state.iteration > WIGGUM_MAX_ITERATIONS {
                        warn!(
                            "Wiggum reached max iterations ({}), stopping",
                            WIGGUM_MAX_ITERATIONS
                        );
                        *wiggum_state = None;
                    } else {
                        info!("Wiggum iteration {} - resending prompt", state.iteration);

                        // Send a portal message with loop status
                        let portal_text = format_wiggum_status(state);
                        if send_wiggum_portal(ws_write, output_buffer, agent_type, portal_text)
                            .await
                            .is_err()
                        {
                            error!("Failed to send wiggum portal message");
                            return Some(ConnectionResult::Disconnected(
                                connection_start.elapsed(),
                            ));
                        }

                        // Reset loop_start for the new iteration
                        state.loop_start = Instant::now();

                        // Resend the prompt
                        let mut prompt = wiggum_prompt(&state.original_prompt);
                        let mut display_event =
                            automated_user_echo_value(state.original_prompt.clone(), session_id);
                        // A compaction mid-loop re-armed the reminder; this
                        // resend is the next input, so it carries it.
                        if reminder_pending.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            let (text, display) =
                                super::portal_reminder::fold_session_start_reminder(
                                    prompt,
                                    Some(display_event.clone()),
                                    claude_session.config().plugin_skill_reminder.as_deref(),
                                    |text| automated_user_echo_value(text.to_string(), session_id),
                                );
                            prompt = text;
                            display_event = display.unwrap_or(display_event);
                        }
                        if let Err(e) = claude_session
                            .send_input_with_display(
                                serde_json::Value::String(prompt),
                                Some(display_event),
                            )
                            .await
                        {
                            error!("Failed to resend wiggum prompt: {}", e);
                            *wiggum_state = None;
                            return Some(ConnectionResult::AgentExited);
                        }
                    }
                }
            } else if matches!(&output, ClaudeOutput::Result(_)) && wiggum_state.is_some() {
                // Send final completion portal message
                if let Some(ref mut state) = wiggum_state {
                    let loop_duration = state.loop_start.elapsed();
                    state.loop_durations.push(loop_duration);
                    if state.loop_durations.len() > 10 {
                        state.loop_durations.remove(0);
                    }

                    let total: Duration = state.loop_durations.iter().sum();
                    let portal_text = format!(
                        "**Wiggum complete** after **{}** iteration{} (total: {})",
                        state.iteration,
                        if state.iteration == 1 { "" } else { "s" },
                        format_duration(total.as_millis() as u64),
                    );
                    if send_wiggum_portal(ws_write, output_buffer, agent_type, portal_text)
                        .await
                        .is_err()
                    {
                        error!("Failed to send wiggum completion portal message");
                    }
                }
                // Clear wiggum state when done
                *wiggum_state = None;
            }

            if matches!(&output, ClaudeOutput::Result(_)) && wiggum_state.is_none() {
                debug!("--- ready for input ---");
            }
            None
        }
        Some(SessionEvent::PermissionRequest {
            request_id,
            tool_name,
            input,
            permission_suggestions,
        }) => {
            // `Session` hands these as opaque wire JSON (it's protocol-neutral);
            // re-parse into the typed `ProxyToServer` wire form at the proxy
            // edge. Unparseable entries are dropped rather than failing the
            // request (claude emits well-formed suggestions; codex emits none).
            let permission_suggestions: Vec<claude_codes::io::PermissionSuggestion> =
                permission_suggestions
                    .into_iter()
                    .filter_map(|s| serde_json::from_value(s).ok())
                    .collect();
            // Send permission request directly to WebSocket
            let msg = ProxyToServer::PermissionRequest {
                request_id,
                tool_name,
                input,
                permission_suggestions,
            };
            let mut ws = ws_write.lock().await;
            if let Err(e) = ws.send(msg).await {
                error!("Failed to send permission request to backend: {}", e);
                return Some(ConnectionResult::Disconnected(connection_start.elapsed()));
            }
            None
        }
        Some(SessionEvent::SessionNotFound) => {
            warn!("Session not found (from library event)");
            Some(ConnectionResult::SessionNotFound)
        }
        Some(SessionEvent::Exited { code }) => {
            info!("Claude session exited with code {}", code);
            Some(ConnectionResult::AgentExited)
        }
        Some(SessionEvent::TurnMetricsReady(_)) => {
            // Handled in run_main_loop before calling this function
            unreachable!(
                "TurnMetricsReady should be handled before calling handle_session_event_with_wiggum"
            );
        }
        Some(SessionEvent::CodexThreadId(_)) => {
            // Handled in run_main_loop before calling this function
            unreachable!(
                "CodexThreadId should be handled before calling handle_session_event_with_wiggum"
            );
        }
        Some(SessionEvent::SessionLimitReached { .. }) => {
            // Handled in run_main_loop before calling this function
            unreachable!(
                "SessionLimitReached should be handled before calling handle_session_event_with_wiggum"
            );
        }
        Some(SessionEvent::Ephemeral(_)) => {
            // Handled in session_event.rs (forwarded as ProxyToServer::Ephemeral)
            // before calling this function — same as ToolProgress below.
            unreachable!(
                "Ephemeral should be handled before calling handle_session_event_with_wiggum"
            );
        }
        Some(SessionEvent::PermissionCancelled { .. }) => {
            unreachable!("PermissionCancelled is handled by agent-neutral dispatch");
        }
        Some(SessionEvent::ToolProgress { .. }) => {
            // Handled in run_main_loop (session_event::handle_next_event) before
            // calling this function — forwarded as a typed side-channel.
            unreachable!(
                "ToolProgress should be handled before calling handle_session_event_with_wiggum"
            );
        }
        Some(SessionEvent::Error(e)) => {
            let err_msg = e.to_string();
            error!("Session error: {}", err_msg);
            if err_msg.contains("Connection closed") || err_msg.contains("Claude stderr") {
                // Claude exited immediately — print a user-visible hint
                eprintln!();
                eprintln!("Claude CLI exited unexpectedly.");
                if let Some(stderr_start) = err_msg.find("Claude stderr: ") {
                    let stderr_text = &err_msg[stderr_start + 15..];
                    eprintln!("stderr: {}", stderr_text);
                } else {
                    eprintln!("No output from Claude. Is `claude` installed and on your PATH?");
                    eprintln!("Try running: claude --version");
                }
                eprintln!();
            }
            Some(ConnectionResult::AgentExited)
        }
        None => {
            // Session has ended
            info!("Claude session ended");
            Some(ConnectionResult::AgentExited)
        }
    }
}

fn check_wiggum_done(result: &claude_codes::io::ResultMessage) -> bool {
    // Check if it was an error (don't continue on errors)
    if result.is_error {
        warn!("Wiggum stopping due to error");
        return true;
    }

    // The result message has a `result` field which contains Claude's final
    // text response. Wiggum only stops when the agent follows the prompt and
    // responds with DONE as the whole answer. Phrases like "not done" or
    // "done with step 1" are progress updates and must keep looping.
    if let Some(ref result_text) = result.result {
        let trimmed = result_text.trim();
        if is_standalone_done(trimmed) {
            info!("Wiggum complete: Claude responded with DONE");
            return true;
        }
    }

    false // Continue the loop
}

fn is_standalone_done(text: &str) -> bool {
    let text = text.trim();
    if text.len() < "DONE".len() {
        return false;
    }

    let (head, tail) = text.split_at("DONE".len());
    if !head.eq_ignore_ascii_case("DONE") {
        return false;
    }

    tail.chars()
        .all(|c| matches!(c, '.' | '!' | '?' | ':' | ';') || c.is_whitespace())
}

/// Build the portal message text for a wiggum loop iteration
fn format_wiggum_status(state: &WiggumState) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "**Wiggum** loop **{}** / {}",
        state.iteration, WIGGUM_MAX_ITERATIONS,
    ));

    if !state.loop_durations.is_empty() {
        lines.push(String::new());
        lines.push("| Loop | Duration |".to_string());
        lines.push("|-----:|---------:|".to_string());

        let start_iter = state.iteration as usize - state.loop_durations.len();
        for (i, d) in state.loop_durations.iter().enumerate() {
            lines.push(format!(
                "| {} | {} |",
                start_iter + i,
                format_duration(d.as_millis() as u64)
            ));
        }

        let total: Duration = state.loop_durations.iter().sum();
        let avg = total / state.loop_durations.len() as u32;
        lines.push(format!(
            "\nAvg: **{}** | Total: **{}**",
            format_duration(avg.as_millis() as u64),
            format_duration(total.as_millis() as u64),
        ));
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_codes::io::{ResultMessage, ResultSubtype};

    fn result_message(result: &str) -> ResultMessage {
        ResultMessage {
            subtype: ResultSubtype::Success,
            written_at: None,
            code_mode_refusal: None,
            is_error: false,
            duration_ms: 0,
            duration_api_ms: 0,
            ttft_ms: None,
            ttft_stream_ms: None,
            first_content_frame_ms: None,
            first_stream_post_ms: None,
            first_stream_post_ack_ms: None,
            first_stream_post_queue_wait_ms: None,
            first_stream_post_queued_behind: None,
            first_stream_post_wall_ms: None,
            frame_received_wall_ms: None,
            frame_enqueued_wall_ms: None,
            frame_intake_phases_ms: None,
            turn_started_wall_ms: None,
            // Queue timing and resume kind are absent in this synthetic result.
            first_text_post_queue_wait_ms: None,
            first_text_post_queued_behind: None,
            turn_start_resume_kind: None,
            // Remote text-upload pacing is absent from synthetic local results.
            text_post_count: None,
            text_post_gap_over_500ms_count: None,
            text_post_flush_timer_max_late_ms: None,
            first_text_post_ms: None,
            first_text_post_wall_ms: None,
            time_to_request_ms: None,
            // 2.1.286 remote/startup timing and terminal API error are optional.
            time_to_request_phases_ms: None,
            // Attachment diagnostics and feature-flag timing are absent in this fixture.
            input_attachments_detail: None,
            memory_check_detail: None,
            // Request-build breakdowns added in 2.1.317 are absent in this fixture.
            tool_schema_build_detail: None,
            message_normalization_detail: None,
            request_build_detail: None,
            process_turn_states: None,
            // Per-thread CPU samples are optional and absent from synthetic results.
            process_turn_threads: None,
            flag_fetch_kick: None,
            process_turn_index: None,
            time_to_request_cpu_ms: None,
            time_to_request_loop_lag_ms: None,
            time_to_request_major_faults: None,
            turn_start_phases_ms: None,
            turn_start_control_requests_ms: None,
            api_error: None,
            // Optional 2.1.325 diagnostics are absent from synthetic loop results.
            api_error_type: None,
            policy_answer: None,
            policy_answer_reason: None,
            restored_rewind: None,
            invalid_config_file: None,
            tool_pool_build_lapsed_count: None,
            tool_pool_moved_at_lapse_count: None,
            tool_pool_limit_ms: None,
            // 2.1.300 API provenance and hosted-worker diagnostics are absent locally.
            api_error_origin: None,
            interrupted_by_shutdown: None,
            handoff_intake_phases_ms: None,
            process_rss_mib_turn_start: None,
            process_anon_mib_turn_start: None,
            process_rss_mib_result: None,
            process_anon_mib_result: None,
            process_peak_rss_mib: None,
            process_cpu_ms_between_turns: None,
            process_wall_ms_between_turns: None,
            process_cpu_ms_turn: None,
            process_wall_ms_turn: None,
            // Shell accounting is optional and absent from synthetic results.
            shell_cpu_ms_turn: None,
            shell_cpu_ms_since_last_result: None,
            shell_wall_ms_since_last_result: None,
            // Streaming and startup telemetry are absent in this synthetic result.
            process_wall_ms_streaming: None,
            process_cpu_ms_streaming: None,
            main_stream_count: None,
            main_stream_event_count: None,
            main_stream_chunk_count: None,
            process_start_tuning: None,
            process_start_purge_delay_ms: None,
            process_garbage_collections: None,
            num_turns: 1,
            result: Some(result.to_string()),
            subagent_stats: None,
            session_id: "test-session".to_string(),
            total_cost_usd: 0.0,
            usage: None,
            permission_denials: Vec::new(),
            errors: Vec::new(),
            uuid: None,
            api_error_status: None,
            api_error_code: None,
            startup_failure_reason: None,
            // Synthetic results do not carry a claude.ai credential expiry.
            credential_expires_at: None,
            // Remote timing and safety diagnostics are absent in synthetic results.
            resume_store_confirm_detail: None,
            safety_stops: None,
            stopped_by_permission_check: None,
            stop_reason: None,
            terminal_reason: None,
            message_undelivered: None,
            fast_mode_state: None,
            model_usage: None,
            model_usage_since_last_result: None,
            // 2.1.160 additions — all absent in a minimal test result.
            time_to_request_from_spawn_ms: None,
            warm_spare_claimed: None,
            time_origin_ms: None,
            structured_output: None,
            deferred_tool_use: None,
            origin: None,
            // 2.1.163/2.1.164 additions — also absent here.
            request_sent_wall_ms: None,
            // Server receipt and prompt-size timing are absent in local results.
            first_request_input_tokens: None,
            first_request_cache_read_input_tokens: None,
            tool_pool_build_count: None,
            user_message_server_received_wall_ms: None,
            user_message_uuid: None,
            user_message_uuids: Vec::new(),
            queued_turn_count: None,
            runner_exit: None,
            resume_reason: None,
            result_index: None,
            local_command: None,
            fast_mode_disabled_reason: None,
            begun_message_ids: None,
            tool_hold_detail: None,
        }
    }

    fn error_result() -> ResultMessage {
        ResultMessage {
            is_error: true,
            result: Some("failed".to_string()),
            ..result_message("failed")
        }
    }

    #[test]
    fn wiggum_done_accepts_standalone_done_only() {
        for text in [
            "DONE", "done", " DONE ", "DONE.", "done.", "DONE!", "DONE?", "DONE:",
        ] {
            assert!(
                check_wiggum_done(&result_message(text)),
                "{text:?} should complete wiggum"
            );
        }
    }

    #[test]
    fn wiggum_done_rejects_progress_phrases_containing_done() {
        for text in [
            "not done",
            "Not done yet.",
            "done with step 1",
            "DONE with setup",
            "almost DONE",
            "DONE - continuing",
            "Done, next I will test",
        ] {
            assert!(
                !check_wiggum_done(&result_message(text)),
                "{text:?} should keep wiggum running"
            );
        }
    }

    #[test]
    fn wiggum_done_still_stops_on_error_result() {
        assert!(check_wiggum_done(&error_result()));
    }
}
