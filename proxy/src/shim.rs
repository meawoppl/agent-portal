//! Shim mode: transparent proxy between a parent process (e.g., VS Code) and Claude.
//!
//! In shim mode, the proxy acts as a stdin/stdout bridge. All claude output is
//! forwarded to stdout (for the parent process) while also being sent to the
//! portal backend via WebSocket. Input from both stdin and the portal web UI
//! reaches claude's stdin. This enables VS Code extension sessions to appear
//! in the portal dashboard.
//!
//! All diagnostic output goes to stderr only — stdout is reserved for claude I/O.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::session::{
    ack_portal_input, connect_to_backend, register_session, wiggum_prompt, Backoff,
    PermissionResponseData, ProxySessionConfig, SharedWsWrite, WsEvent,
};
use anyhow::Result;
use claude_codes::io::{
    ContentBlock, ControlRequestPayload, ControlResponse, ControlResponseMessage,
    ControlResponsePayload, UserMessage,
};
use claude_codes::{ClaudeInput, ClaudeOutput};
use claude_session_lib::{
    add_portal_tool_reminders, claude_cli_args, claude_control_response,
    claude_supports_prompt_suggestions,
};
use session_lib::git_metadata::get_git_branch;
use session_lib::output_buffer::PendingOutputBuffer;
use session_lib::PermissionDecision;
use shared::ProxyToServer;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

/// How many answered request ids to remember for duplicate suppression. A
/// duplicate is the other client (VS Code or the portal) answering the same
/// prompt moments later, so recent history is all that matters; older ids are
/// forgotten to keep long sessions bounded.
const ANSWERED_MEMORY: usize = 256;

/// Permission requests both VS Code and the portal may answer, so the second
/// answer to reach the shim can be dropped.
///
/// A request is pending until either client answers it or Claude withdraws it
/// (`control_cancel_request`); it is then remembered as answered, in a bounded
/// FIFO, so a late duplicate is still recognised.
#[derive(Debug, Default)]
struct PermissionTracker {
    pending: HashSet<String>,
    answered: VecDeque<String>,
}

/// What an incoming answer is relative to the tracked requests.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// The first answer to a pending request.
    First,
    /// The request was already answered or withdrawn.
    Duplicate,
    /// Not a request this shim saw (e.g. issued before a restart).
    Unknown,
}

impl PermissionTracker {
    fn track(&mut self, request_id: String) {
        self.pending.insert(request_id);
    }

    /// Record an answer and classify it.
    fn answer(&mut self, request_id: &str) -> Answer {
        if self.pending.remove(request_id) {
            self.remember_answered(request_id);
            Answer::First
        } else if self.answered.iter().any(|id| id == request_id) {
            Answer::Duplicate
        } else {
            Answer::Unknown
        }
    }

    /// Claude withdrew the request; any answer that still arrives is stale.
    fn cancel(&mut self, request_id: &str) {
        if self.pending.remove(request_id) {
            self.remember_answered(request_id);
        }
    }

    fn remember_answered(&mut self, request_id: &str) {
        self.answered.push_back(request_id.to_string());
        if self.answered.len() > ANSWERED_MEMORY {
            self.answered.pop_front();
        }
    }
}

/// Run the shim: spawn claude, bridge stdin/stdout, connect to portal.
///
/// This function calls `std::process::exit` with claude's exit code when claude exits,
/// so it effectively never returns normally.
pub async fn run_shim(config: ProxySessionConfig) -> Result<()> {
    info!("Starting shim mode");

    // Spawn claude binary with the same flags as claude-session-lib
    let prompt_suggestions =
        claude_supports_prompt_suggestions(std::path::Path::new("claude")).await;
    let (mut child, tool_reminders) = spawn_claude(&config, prompt_suggestions)?;

    let claude_stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to capture claude stdin"))?;
    let claude_stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to capture claude stdout"))?;
    let claude_stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to capture claude stderr"))?;

    // Shared handle to claude's stdin (both VS Code input and portal input write here)
    let claude_stdin = Arc::new(Mutex::new(claude_stdin));

    // Permission dedup state
    let permissions = Arc::new(Mutex::new(PermissionTracker::default()));

    // Pipe claude's stderr to our stderr
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(claude_stderr).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            eprintln!("{line}");
        }
    });

    // Output buffer for reliable delivery to portal
    let output_buffer = Arc::new(Mutex::new(PendingOutputBuffer::new(config.session_id)?));

    // Channel for portal-sent message texts (for user echo dedup in VS Code).
    // The sender is used in the WS connection loop; the receiver lives in the
    // stdout reader task where it's drained synchronously via try_recv() — no
    // async Mutex in the hot path.
    let (portal_text_tx, portal_text_rx) = mpsc::unbounded_channel::<String>();

    // On resume, don't filter user echoes until first stdin input arrives.
    // During resume replay, Claude re-emits all past user messages and VS Code needs them.
    let filtering_active = Arc::new(AtomicBool::new(!config.resume));

    // Run the connection loop (reconnects automatically)
    run_shim_loop(
        &config,
        claude_stdout,
        claude_stdin,
        permissions,
        output_buffer,
        portal_text_tx,
        portal_text_rx,
        filtering_active,
    )
    .await;

    // Wait for claude to finish and exit with its exit code
    let code = match child.wait().await {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            error!("Failed to wait for claude: {}", e);
            1
        }
    };

    stderr_task.abort();
    info!("Claude exited with code {}", code);
    drop(tool_reminders);
    std::process::exit(code);
}

/// Spawn the claude binary with piped stdin/stdout/stderr.
fn spawn_claude(
    config: &ProxySessionConfig,
    prompt_suggestions: bool,
) -> Result<(
    tokio::process::Child,
    claude_session_lib::PortalToolReminders,
)> {
    let mut cmd = Command::new("claude");
    // Shim mode wraps claude directly and keeps no conversation sidecar, so
    // there is no learned conversation id or fork source to pass.
    let mut args = claude_cli_args(
        config.session_id,
        config.resume,
        None,
        None,
        prompt_suggestions,
        &config.claude_args,
    );
    let tool_reminders = add_portal_tool_reminders(&mut args)?;
    cmd.args(args);

    cmd.current_dir(&config.working_directory);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    info!(
        "Spawning claude in shim mode (session={}, resume={})",
        config.session_id, config.resume
    );

    let child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to spawn claude: {e}"))?;
    Ok((child, tool_reminders))
}

/// Main shim loop with WebSocket reconnection.
///
/// Reads claude's stdout and forwards to both our stdout and the portal backend.
/// Reads our stdin and portal WebSocket input, forwards both to claude's stdin.
#[allow(clippy::too_many_arguments)]
async fn run_shim_loop(
    config: &ProxySessionConfig,
    claude_stdout: tokio::process::ChildStdout,
    claude_stdin: Arc<Mutex<tokio::process::ChildStdin>>,
    permissions: Arc<Mutex<PermissionTracker>>,
    output_buffer: Arc<Mutex<PendingOutputBuffer>>,
    portal_text_tx: mpsc::UnboundedSender<String>,
    portal_text_rx: mpsc::UnboundedReceiver<String>,
    filtering_active: Arc<AtomicBool>,
) {
    let mut backoff = Backoff::new();
    let mut first_connection = true;
    let mut claude_stdout_reader = BufReader::new(claude_stdout).lines();

    // Channel for sequenced outputs to send to portal (seq assigned at buffer push time)
    let (output_line_tx, mut output_line_rx) =
        mpsc::unbounded_channel::<(u64, serde_json::Value)>();

    // Channel for permission requests extracted from claude stdout
    let (perm_request_tx, mut perm_request_rx) = mpsc::unbounded_channel::<ProxyToServer>();

    // Our stdout handle (for forwarding to VS Code)
    let our_stdout = Arc::new(Mutex::new(tokio::io::stdout()));

    // Our stdin (from VS Code)
    let own_stdin = tokio::io::stdin();
    let mut own_stdin_reader = BufReader::new(own_stdin).lines();

    // Read claude stdout and forward to our stdout + output channel
    // This runs independently of the WebSocket connection
    let output_buffer_for_reader = output_buffer.clone();
    let our_stdout_for_reader = our_stdout.clone();
    let permissions_for_reader = permissions.clone();
    let filtering_for_reader = filtering_active.clone();
    let session_id_for_reader = config.session_id;

    // Flips to true when Claude's stdout ends, so the reconnect loop below can
    // stop waiting for the backend and let the shim exit with Claude's code.
    let (claude_exited_tx, mut claude_exited) = watch::channel(false);

    // Claude stdout reader task: reads lines, forwards to stdout and queues for portal.
    //
    // User echo dedup: when --replay-user-messages is active, Claude echoes every user
    // message back on stdout. VS Code already displays what the user typed, so these
    // echoes create duplicates. We filter them out UNLESS the message came from the
    // portal (which VS Code doesn't know about and needs to see).
    //
    // Portal-sent texts arrive via channel (try_recv, non-blocking) to avoid any
    // async Mutex in this hot path.
    let stdout_reader_task = tokio::spawn(async move {
        let mut portal_text_rx = portal_text_rx;
        let mut portal_texts: Vec<String> = Vec::new();

        while let Ok(Some(line)) = claude_stdout_reader.next_line().await {
            // Drain any new portal-sent texts (non-blocking, no Mutex)
            while let Ok(text) = portal_text_rx.try_recv() {
                portal_texts.push(text);
            }

            // Parse the line into a typed ClaudeOutput up front. Lines that aren't
            // valid JSON or don't match a known ClaudeOutput variant yield None;
            // those still pass through to VS Code unchanged but skip portal dispatch.
            let parsed = serde_json::from_str::<ClaudeOutput>(&line).ok();

            // Decide if this line should go to VS Code stdout.
            // All non-user messages always go through. For user echoes, check
            // if it came from the portal (tracked text match) or from VS Code (filter it).
            let forward_to_vscode = match &parsed {
                Some(ClaudeOutput::User(user)) => {
                    if !filtering_for_reader.load(Ordering::Relaxed) {
                        // Resume replay phase — forward all user echoes
                        true
                    } else {
                        // Check if this echo is from a portal-sent message
                        match extract_user_text(user) {
                            Some(ref text) => {
                                if let Some(pos) = portal_texts.iter().position(|t| t == text) {
                                    portal_texts.remove(pos);
                                    true // Portal message — VS Code needs to see it
                                } else {
                                    false // Local echo — VS Code already has it
                                }
                            }
                            None => true, // Can't extract text — forward to be safe
                        }
                    }
                }
                // Non-user typed variants, unknown JSON, or non-JSON: always forward
                _ => true,
            };

            // Forward to VS Code stdout (when appropriate)
            if forward_to_vscode {
                let mut stdout = our_stdout_for_reader.lock().await;
                if let Err(e) = write_line(&mut *stdout, &line).await {
                    error!("Failed to write to stdout: {}", e);
                    break;
                }
            }

            // Dispatch for portal forwarding (independent of VS Code decision).
            match parsed {
                // Suggestions are transient composer UI, not durable transcript
                // messages. Keep them out of the replay/output buffer.
                Some(ClaudeOutput::PromptSuggestion(suggestion)) => {
                    let payload = serde_json::to_value(ClaudeOutput::PromptSuggestion(suggestion))
                        .unwrap_or_default();
                    let _ = perm_request_tx.send(ProxyToServer::Ephemeral {
                        session_id: session_id_for_reader,
                        payload,
                    });
                    continue;
                }
                // Partial-message deltas drive the live view only; the
                // complete `assistant` frames are the durable record.
                Some(ClaudeOutput::StreamEvent(frame)) => {
                    let payload =
                        serde_json::to_value(ClaudeOutput::StreamEvent(frame)).unwrap_or_default();
                    let _ = perm_request_tx.send(ProxyToServer::Ephemeral {
                        session_id: session_id_for_reader,
                        payload,
                    });
                    continue;
                }
                // Protocol noise the portal doesn't need.
                Some(ClaudeOutput::ControlResponse(_)) => continue,
                // Permission request: forward CanUseTool as typed PermissionRequest
                // so the portal shows an interactive approval dialog. Other control
                // request kinds (hooks, mcp, init) are skipped.
                Some(ClaudeOutput::ControlRequest(req)) => {
                    // Claude won't wait for these requests, so leave the prompt usable.
                    if matches!(
                        &req.request,
                        ControlRequestPayload::CanUseTool(tool) if tool.non_blocking == Some(true)
                    ) {
                        continue;
                    }

                    permissions_for_reader
                        .lock()
                        .await
                        .track(req.request_id.clone());
                    debug!("Tracking permission request: {}", req.request_id);

                    if let ControlRequestPayload::CanUseTool(tool_req) = req.request {
                        // Suggestions come from the raw line so every key and
                        // update type Claude sent survives.
                        let permission_suggestions = serde_json::from_str(&line)
                            .map(|raw| {
                                shared::PermissionSuggestion::from_claude_control_request(&raw)
                            })
                            .unwrap_or_default();
                        let _ = perm_request_tx.send(ProxyToServer::PermissionRequest {
                            request_id: req.request_id,
                            tool_name: tool_req.tool_name,
                            input: tool_req.input,
                            permission_suggestions,
                        });
                    }
                    continue;
                }
                // Claude withdrew a prompt: stop treating it as pending and tell
                // the portal to dismiss the card, as the managed session does.
                // The frame is control state, not transcript output.
                Some(ClaudeOutput::ControlCancelRequest(cancel)) => {
                    permissions_for_reader
                        .lock()
                        .await
                        .cancel(&cancel.request_id);
                    let _ = perm_request_tx.send(ProxyToServer::PermissionCancelled {
                        request_id: cancel.request_id,
                    });
                    continue;
                }
                // Other typed variants: buffer and forward to portal as raw Value.
                Some(output) => {
                    let value = match serde_json::to_value(&output) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("Failed to re-serialize ClaudeOutput for portal: {}", e);
                            continue;
                        }
                    };
                    let seq = {
                        let mut buf = output_buffer_for_reader.lock().await;
                        buf.push(value.clone())
                    };
                    let _ = output_line_tx.send((seq, value));
                }
                // Line did not match ClaudeOutput. Fall back to a raw JSON parse so
                // valid-JSON-but-unknown-shape lines still reach the portal. Lines
                // that are not JSON at all skip the portal path entirely (matching
                // pre-refactor behavior).
                None => {
                    let Ok(raw) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue; // non-JSON: don't forward to portal
                    };
                    let seq = {
                        let mut buf = output_buffer_for_reader.lock().await;
                        buf.push(raw.clone())
                    };
                    let _ = output_line_tx.send((seq, raw));
                }
            }
        }
        info!("Claude stdout ended");
        let _ = claude_exited_tx.send(true);
    });

    // Stdin reader task: reads VS Code input, forwards to claude + tracks permissions
    let claude_stdin_for_reader = claude_stdin.clone();
    let permissions_for_stdin = permissions.clone();
    let filtering_for_stdin = filtering_active.clone();

    let stdin_reader_task = tokio::spawn(async move {
        while let Ok(Some(line)) = own_stdin_reader.next_line().await {
            // Activate user echo filtering after first stdin input.
            // On resume, this marks the end of the replay phase.
            filtering_for_stdin.store(true, Ordering::Relaxed);
            // Check if this is a permission response from VS Code (for dedup tracking).
            // Parse via the typed ClaudeOutput enum so the request_id comes from the
            // nested ControlResponsePayload rather than a top-level field probe.
            if let Ok(ClaudeOutput::ControlResponse(resp)) =
                serde_json::from_str::<ClaudeOutput>(&line)
            {
                let request_id = match &resp.response {
                    ControlResponsePayload::Success { request_id, .. }
                    | ControlResponsePayload::Error { request_id, .. } => request_id,
                };
                match permissions_for_stdin.lock().await.answer(request_id) {
                    Answer::First => {
                        debug!("Permission {} answered by VS Code (stdin)", request_id)
                    }
                    // Already answered by portal — still forward to claude
                    // (claude handles duplicate gracefully)
                    Answer::Duplicate => debug!(
                        "Permission {} already answered, forwarding anyway",
                        request_id
                    ),
                    Answer::Unknown => {}
                }
            }

            // Always forward stdin to claude (transparency)
            let mut stdin = claude_stdin_for_reader.lock().await;
            if let Err(e) = write_line(&mut *stdin, &line).await {
                error!("Failed to write to claude stdin: {}", e);
                break;
            }
        }
        info!("Own stdin ended (parent process disconnected)");
    });

    // WebSocket connection loop with reconnection. Every wait outside a live
    // connection races Claude's exit: once Claude is gone there is nothing to
    // reconnect for, and the shim must exit with Claude's code (#2719).
    loop {
        // Connect to portal backend
        let Some(connected) = unless_claude_exited(
            &mut claude_exited,
            connect_to_backend(&config.backend_url, first_connection),
        )
        .await
        else {
            break;
        };
        let conn = match connected {
            Ok(conn) => {
                if !first_connection {
                    info!("Reconnected to portal backend");
                }
                backoff.reset();
                conn
            }
            Err(_) => {
                if first_connection {
                    info!("Portal backend unreachable, continuing without portal");
                } else {
                    warn!(
                        "Failed to reconnect, retrying in {}s",
                        backoff.current_secs()
                    );
                }
                if unless_claude_exited(&mut claude_exited, sleep(backoff.sleep_duration()))
                    .await
                    .is_none()
                {
                    break;
                }
                backoff.advance();
                first_connection = false;
                continue;
            }
        };

        // Register session
        let mut conn = conn;
        let config_with_branch = ProxySessionConfig {
            git_branch: get_git_branch(&config.working_directory),
            ..config.clone()
        };

        let Some(registered) = unless_claude_exited(
            &mut claude_exited,
            register_session(&mut conn, &config_with_branch),
        )
        .await
        else {
            break;
        };
        let tunnel_data_grant = match registered {
            Ok(grant) => grant,
            Err(_) => {
                warn!(
                    "Registration failed, retrying in {}s",
                    backoff.current_secs()
                );
                if unless_claude_exited(&mut claude_exited, sleep(backoff.sleep_duration()))
                    .await
                    .is_none()
                {
                    break;
                }
                backoff.advance();
                first_connection = false;
                continue;
            }
        };

        first_connection = false;

        // Replay pending messages
        {
            let buf = output_buffer.lock().await;
            let pending = buf.pending_count();
            if pending > 0 {
                info!("Replaying {} pending messages", pending);
                for p in buf.get_pending() {
                    let msg = ProxyToServer::SequencedOutput {
                        seq: p.seq,
                        content: p.content.clone(),
                        agent_type: config.agent_type,
                    };
                    if let Err(e) = conn.send(msg).await {
                        error!("Failed to replay: {}", e);
                        break;
                    }
                }
            }
        }

        // Run message loop for this connection
        let connection_start = Instant::now();
        let result = run_shim_connection(
            config,
            conn,
            &mut output_line_rx,
            &mut perm_request_rx,
            claude_stdin.clone(),
            permissions.clone(),
            output_buffer.clone(),
            portal_text_tx.clone(),
            tunnel_data_grant,
        )
        .await;

        // Persist buffer on disconnect
        if let Err(e) = output_buffer.lock().await.persist() {
            warn!("Failed to persist buffer: {}", e);
        }

        match result {
            ShimConnectionResult::ClaudeExited => {
                info!("Claude exited, shutting down shim");
                stdout_reader_task.abort();
                stdin_reader_task.abort();
                return;
            }
            ShimConnectionResult::Disconnected => {
                backoff.reset_if_stable(connection_start.elapsed());
                let pending = output_buffer.lock().await.pending_count();
                warn!(
                    "Portal disconnected, {} pending messages, reconnecting in {}s",
                    pending,
                    backoff.current_secs()
                );
                if unless_claude_exited(&mut claude_exited, sleep(backoff.sleep_duration()))
                    .await
                    .is_none()
                {
                    break;
                }
                backoff.advance();
            }
            ShimConnectionResult::ServerShutdown(delay) => {
                backoff.reset();
                info!(
                    "Server shutting down, reconnecting in {}ms",
                    delay.as_millis()
                );
                if unless_claude_exited(&mut claude_exited, sleep(delay))
                    .await
                    .is_none()
                {
                    break;
                }
            }
            ShimConnectionResult::SessionTerminated => {
                info!("Session terminated by server, not reconnecting");
                stdout_reader_task.abort();
                stdin_reader_task.abort();
                return;
            }
        }
    }

    info!("Claude exited while disconnected from the portal, shutting down shim");
    stdout_reader_task.abort();
    stdin_reader_task.abort();
}

/// Run `fut`, or give up with `None` as soon as Claude has exited (or the
/// stdout reader that reports it is gone).
async fn unless_claude_exited<F: std::future::Future>(
    claude_exited: &mut watch::Receiver<bool>,
    fut: F,
) -> Option<F::Output> {
    tokio::select! {
        out = fut => Some(out),
        _ = claude_exited.wait_for(|exited| *exited) => None,
    }
}

enum ShimConnectionResult {
    ClaudeExited,
    Disconnected,
    ServerShutdown(Duration),
    SessionTerminated,
}

/// Run the message loop for a single WebSocket connection.
#[allow(clippy::too_many_arguments)]
async fn run_shim_connection(
    config: &ProxySessionConfig,
    conn: crate::session::NativeConnection,
    output_line_rx: &mut mpsc::UnboundedReceiver<(u64, serde_json::Value)>,
    perm_request_rx: &mut mpsc::UnboundedReceiver<ProxyToServer>,
    claude_stdin: Arc<Mutex<tokio::process::ChildStdin>>,
    permissions: Arc<Mutex<PermissionTracker>>,
    output_buffer: Arc<Mutex<PendingOutputBuffer>>,
    portal_text_tx: mpsc::UnboundedSender<String>,
    tunnel_data_grant: Option<(String, shared::TunnelSizing)>,
) -> ShimConnectionResult {
    let (ws_write, ws_read) = conn.split();
    let ws_write: SharedWsWrite = Arc::new(Mutex::new(ws_write));

    // Per-connection port-forward tunnel state (docs/PORT_FORWARDING.md);
    // the backend replays `ForwardOpen`s after registration.
    let tunnel = session_lib::tunnel::TunnelManager::new(ws_write.clone());

    // Bring up the binary data plane, if the backend issued a ticket (#1506).
    // Non-fatal, and owned by the manager: `tunnel.shutdown()` at the end of
    // this connection aborts it, so reconnects don't leak sockets (#1859).
    if let Some((ticket, sizing)) = tunnel_data_grant {
        tunnel.start_data_plane(config.backend_url.clone(), ticket, sizing);
    }

    // Single event channel for all WebSocket reader events
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<WsEvent>();

    let reader_task =
        crate::session::spawn_ws_reader(ws_read, ws_write.clone(), event_tx, tunnel.clone());

    // Main select loop
    let result = loop {
        tokio::select! {
            // WebSocket events from portal (unified channel)
            event = event_rx.recv() => {
                match event {
                    Some(WsEvent::Input(input)) => {
                        debug!("Portal input: {}", shared::fmt::truncate_str(&input.text, 80));
                        let _ = portal_text_tx.send(input.text.clone());
                        let mut stdin = claude_stdin.lock().await;
                        let claude_input =
                            ClaudeInput::user_message(&input.text, config.session_id);
                        if let Ok(json_line) = serde_json::to_string(&claude_input) {
                            if let Err(e) = write_line(&mut *stdin, &json_line).await {
                                error!("Failed to write portal input to claude: {}", e);
                                break ShimConnectionResult::ClaudeExited;
                            }
                            ack_portal_input(&ws_write, input.ack).await;
                        }
                    }
                    Some(WsEvent::WiggumActivation(input)) => {
                        let prompt_text = input.text;
                        let ack = input.ack;
                        debug!(
                            "Portal wiggum input: {}",
                            shared::fmt::truncate_str(&prompt_text, 60)
                        );
                        let prompt = wiggum_prompt(&prompt_text);
                        let _ = portal_text_tx.send(prompt.clone());
                        let mut stdin = claude_stdin.lock().await;
                        let input = ClaudeInput::user_message(&prompt, config.session_id);
                        if let Ok(json_line) = serde_json::to_string(&input) {
                            if let Err(e) = write_line(&mut *stdin, &json_line).await {
                                error!("Failed to write wiggum input to claude: {}", e);
                                break ShimConnectionResult::ClaudeExited;
                            }
                            ack_portal_input(&ws_write, ack).await;
                        }
                    }
                    Some(WsEvent::PermissionResponse(perm_response)) => {
                        let request_id = &perm_response.request_id;
                        let should_forward = match permissions.lock().await.answer(request_id) {
                            Answer::First => {
                                debug!("Permission {} answered by portal", request_id);
                                true
                            }
                            Answer::Duplicate => {
                                debug!("Permission {} already answered, ignoring portal response", request_id);
                                false
                            }
                            Answer::Unknown => {
                                warn!("Unknown permission {}, forwarding", request_id);
                                true
                            }
                        };

                        if should_forward {
                            let ctrl_response: ControlResponseMessage = build_control_response(&perm_response).into();
                            if let Ok(json_line) = serde_json::to_string(&ctrl_response) {
                                let mut stdin = claude_stdin.lock().await;
                                if let Err(e) = write_line(&mut *stdin, &json_line).await {
                                    error!("Failed to write permission response to claude: {}", e);
                                    break ShimConnectionResult::ClaudeExited;
                                }
                            }
                        }
                    }
                    Some(WsEvent::OutputAck(ack_seq)) => {
                        let mut buf = output_buffer.lock().await;
                        buf.acknowledge(ack_seq);
                        if let Err(e) = buf.persist() {
                            warn!("Failed to persist buffer after ack: {}", e);
                        }
                    }
                    Some(WsEvent::GracefulShutdown(delay_ms)) => {
                        break ShimConnectionResult::ServerShutdown(
                            Duration::from_millis(delay_ms)
                        );
                    }
                    Some(WsEvent::SessionTerminated) => {
                        break ShimConnectionResult::SessionTerminated;
                    }
                    Some(WsEvent::Interrupt) => {
                        info!("Sending interrupt to Claude");
                        let mut stdin = claude_stdin.lock().await;
                        match interrupt_control_request_line() {
                            Ok(json_line) => {
                                if let Err(e) = write_line(&mut *stdin, &json_line).await {
                                    error!("Failed to write interrupt to claude: {}", e);
                                    break ShimConnectionResult::ClaudeExited;
                                }
                            }
                            Err(e) => error!("Failed to serialize interrupt request: {}", e),
                        }
                    }
                    Some(WsEvent::FileDownloadRequest(request)) => {
                        let response = read_download_file(&config.working_directory, &request).await;
                        let msg = ProxyToServer::FileDownloadResponse(response);
                        let mut ws = ws_write.lock().await;
                        if let Err(e) = ws.send(msg).await {
                            error!("Failed to send file download response: {}", e);
                            break ShimConnectionResult::Disconnected;
                        }
                    }
                    Some(WsEvent::Disconnect) | None => {
                        info!("Portal WebSocket disconnected");
                        break ShimConnectionResult::Disconnected;
                    }
                }
            }

            // Claude output ready to send to portal (seq was assigned at buffer
            // push time). The channel closes only once the stdout reader has
            // ended and every queued line was delivered: Claude has exited.
            output = output_line_rx.recv() => {
                let Some((seq, content)) = output else {
                    info!("Claude stdout closed, ending portal connection");
                    break ShimConnectionResult::ClaudeExited;
                };
                let msg = ProxyToServer::SequencedOutput {
                    seq,
                    content,
                    agent_type: config.agent_type,
                };
                let mut ws = ws_write.lock().await;
                if let Err(e) = ws.send(msg).await {
                    error!("Failed to send output to portal: {}", e);
                    break ShimConnectionResult::Disconnected;
                }
            }

            // Permission request or cancellation from claude → send as typed frame
            Some(perm_msg) = perm_request_rx.recv() => {
                let mut ws = ws_write.lock().await;
                if let Err(e) = ws.send(perm_msg).await {
                    error!("Failed to send permission request to portal: {}", e);
                    break ShimConnectionResult::Disconnected;
                }
            }
        }
    };

    reader_task.abort();
    tunnel.shutdown().await;
    result
}

/// Write a line followed by a newline, then flush.
async fn write_line<W>(writer: &mut W, line: &str) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

async fn read_download_file(
    working_directory: &str,
    request: &shared::FileDownloadRequestFields,
) -> shared::FileDownloadResponseFields {
    use base64::Engine;
    use std::path::{Component, Path};

    let fail = |error: &str| shared::FileDownloadResponseFields {
        request_id: request.request_id,
        success: false,
        filename: None,
        media_type: None,
        size: None,
        data_base64: None,
        error: Some(error.to_string()),
    };

    let requested = Path::new(&request.path);
    if requested.is_absolute()
        || requested.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return fail("invalid relative path");
    }

    let root = match tokio::fs::canonicalize(working_directory).await {
        Ok(path) => path,
        Err(_) => return fail("working directory is unavailable"),
    };
    let canonical = match tokio::fs::canonicalize(root.join(requested)).await {
        Ok(path) => path,
        Err(_) => return fail("file not found"),
    };
    if !canonical.starts_with(&root) {
        return fail("path escapes working directory");
    }

    let metadata = match tokio::fs::metadata(&canonical).await {
        Ok(metadata) => metadata,
        Err(_) => return fail("file not found"),
    };
    if !metadata.is_file() {
        return fail("path is not a file");
    }
    if metadata.len() > request.max_bytes {
        return fail("file exceeds size limit");
    }

    let bytes = match tokio::fs::read(&canonical).await {
        Ok(bytes) => bytes,
        Err(_) => return fail("failed to read file"),
    };
    if bytes.len() as u64 > request.max_bytes {
        return fail("file exceeds size limit");
    }

    let filename = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download")
        .to_string();

    shared::FileDownloadResponseFields {
        request_id: request.request_id,
        success: true,
        filename: Some(filename),
        media_type: Some("application/octet-stream".to_string()),
        size: Some(bytes.len() as u64),
        data_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        error: None,
    }
}

/// Extract the text content from a user message echo.
///
/// Walks `msg.message.content` typed and concatenates the text of every
/// `ContentBlock::Text` block. Returns `None` if the message has no text blocks
/// (safe fallback: caller forwards to VS Code).
fn extract_user_text(msg: &UserMessage) -> Option<String> {
    let texts: Vec<&str> = msg
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join(""))
    }
}

/// Serialize an interrupt as a wrapped `control_request` line for claude's stdin.
///
/// Built with the typed `claude_codes::ClaudeInput::interrupt()` (SDK #218),
/// which serializes to the `control_request` envelope with a unique
/// `request_id` the CLI requires to cancel the turn.
fn interrupt_control_request_line() -> Result<String, serde_json::Error> {
    let input = ClaudeInput::interrupt(format!("interrupt-{}", uuid::Uuid::new_v4()));
    serde_json::to_string(&input)
}

/// Build a ControlResponse from a portal PermissionResponse with the same
/// mapping the managed Claude session uses.
fn build_control_response(perm: &PermissionResponseData) -> ControlResponse {
    claude_control_response(
        &perm.request_id,
        PermissionDecision {
            human_decision: perm.human_decision,
            allow: perm.allow,
            modified_input: perm.input.clone(),
            remember: perm
                .permissions
                .iter()
                .cloned()
                .map(serde_json::Value::from)
                .collect(),
            reason: perm.reason.clone(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interrupt must go out as a wrapped `control_request` with a unique
    /// `request_id`, or the CLI ignores it.
    #[test]
    fn interrupt_line_is_wrapped_control_request() {
        let line = interrupt_control_request_line().expect("serialize interrupt");
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid json");
        assert_eq!(v["type"], "control_request");
        assert_eq!(v["request"]["subtype"], "interrupt");
        let request_id = v["request_id"].as_str().expect("request_id is a string");
        assert!(
            request_id.starts_with("interrupt-"),
            "request_id should be unique per interrupt, got {request_id}"
        );
        // Distinct request_id on each call (unique per interrupt).
        let line2 = interrupt_control_request_line().expect("serialize interrupt");
        let v2: serde_json::Value = serde_json::from_str(&line2).unwrap();
        assert_ne!(v["request_id"], v2["request_id"]);
    }

    /// The debug preview of portal input used to slice at byte 80 and panic
    /// when a multi-byte character straddled it (#2719).
    #[test]
    fn input_preview_survives_multibyte_char_at_cut() {
        let text = format!("{}é tail", "a".repeat(79));
        assert!(!text.is_char_boundary(80));
        assert_eq!(shared::fmt::truncate_str(&text, 80), "a".repeat(79));
    }

    #[test]
    fn permission_answers_are_first_then_duplicate() {
        let mut tracker = PermissionTracker::default();
        tracker.track("r1".into());
        assert_eq!(tracker.answer("r1"), Answer::First);
        assert_eq!(tracker.answer("r1"), Answer::Duplicate);
        assert_eq!(tracker.answer("never-seen"), Answer::Unknown);
        assert!(tracker.pending.is_empty());
    }

    /// A prompt Claude withdrew is no longer pending, and an answer that
    /// still arrives for it is treated as a stale duplicate.
    #[test]
    fn cancelled_permission_is_settled() {
        let mut tracker = PermissionTracker::default();
        tracker.track("r1".into());
        tracker.cancel("r1");
        assert!(tracker.pending.is_empty());
        assert_eq!(tracker.answer("r1"), Answer::Duplicate);
    }

    /// "Always allow" returns Claude's suggestions verbatim, including the
    /// whole-tool rule (no `ruleContent`) and `addDirectories` update the
    /// old `Permission::from_suggestion` conversion dropped.
    #[test]
    fn remembered_suggestions_are_returned_verbatim() {
        let suggestions = serde_json::json!([
            {"type": "addRules", "rules": [{"toolName": "Bash"}],
             "behavior": "allow", "destination": "localSettings"},
            {"type": "addDirectories", "directories": ["/tmp"], "destination": "session"}
        ]);
        let perm = PermissionResponseData {
            human_decision: None,
            request_id: "r1".to_string(),
            allow: true,
            input: Some(serde_json::json!({"command": "ls"})),
            permissions: serde_json::from_value(suggestions.clone()).unwrap(),
            reason: None,
        };
        let response = serde_json::to_value(build_control_response(&perm)).unwrap();
        let result = &response["response"]["response"];
        assert_eq!(result["behavior"], "allow");
        assert_eq!(result["updatedInput"], serde_json::json!({"command": "ls"}));
        assert_eq!(result["updatedPermissions"], suggestions);
    }

    /// Long sessions must not grow the tracker without bound (#2719).
    #[test]
    fn answered_memory_is_bounded() {
        let mut tracker = PermissionTracker::default();
        for i in 0..(ANSWERED_MEMORY + 50) {
            let id = format!("r{i}");
            tracker.track(id.clone());
            assert_eq!(tracker.answer(&id), Answer::First);
        }
        assert!(tracker.pending.is_empty());
        assert_eq!(tracker.answered.len(), ANSWERED_MEMORY);
        // The oldest ids aged out; the newest are still recognised.
        assert_eq!(tracker.answer("r0"), Answer::Unknown);
        let newest = format!("r{}", ANSWERED_MEMORY + 49);
        assert_eq!(tracker.answer(&newest), Answer::Duplicate);
    }

    /// While the backend is unreachable the reconnect loop sleeps and
    /// redials; Claude exiting must cut that wait short (#2719).
    #[tokio::test]
    async fn claude_exit_interrupts_a_reconnect_wait() {
        let (tx, mut rx) = watch::channel(false);
        let waiter = tokio::spawn(async move {
            unless_claude_exited(&mut rx, sleep(Duration::from_secs(3600))).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        tx.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("must stop waiting once Claude exits")
            .unwrap();
        assert!(outcome.is_none());
    }

    #[tokio::test]
    async fn unless_claude_exited_passes_through_while_claude_runs() {
        let (_tx, mut rx) = watch::channel(false);
        assert_eq!(unless_claude_exited(&mut rx, async { 7 }).await, Some(7));
    }

    /// If the stdout reader is gone without reporting, treat Claude as gone
    /// rather than waiting forever.
    #[tokio::test]
    async fn lost_exit_reporter_counts_as_exit() {
        let (tx, mut rx) = watch::channel(false);
        drop(tx);
        let outcome = unless_claude_exited(&mut rx, sleep(Duration::from_secs(3600))).await;
        assert!(outcome.is_none());
    }
}
