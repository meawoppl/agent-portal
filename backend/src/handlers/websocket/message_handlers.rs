use super::{CompactionPhase, ProxySender, SessionId, SessionManager};
use crate::db::DbPool;
use diesel::prelude::*;
use serde::Deserialize;
use shared::{AgentType, PortalContent, PortalMessage, SendMode, ServerToClient, ServerToProxy};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Re-sync a reconnected proxy's forward-port allowlist from the DB: one
/// `ForwardOpen` per active `session_forwards` row (docs/PORT_FORWARDING.md).
/// The proxy answers each with an unsolicited `ForwardStatus`, which the
/// backend drops — nothing is waiting on a replayed open.
pub fn replay_forward_opens_from_db(db_pool: &DbPool, session_id: Uuid, sender: &ProxySender) {
    use crate::schema::session_forwards;

    let mut conn = match db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            error!("Failed to get DB connection for forward replay: {}", e);
            return;
        }
    };

    let ports: Vec<i32> = match session_forwards::table
        .filter(session_forwards::session_id.eq(session_id))
        .select(session_forwards::port)
        .order(session_forwards::port.asc())
        .load(&mut conn)
    {
        Ok(ports) => ports,
        Err(e) => {
            error!("Failed to load forwards for session {}: {}", session_id, e);
            return;
        }
    };

    for port in &ports {
        let _ = sender.send(ServerToProxy::ForwardOpen(shared::ForwardPortFields {
            port: *port as u16,
        }));
    }
    if !ports.is_empty() {
        info!(
            "Replayed {} forward(s) to session {}: {:?}",
            ports.len(),
            session_id,
            ports
        );
    }
}

/// Replay pending inputs from the database to a reconnected proxy.
/// Returns the number of inputs replayed.
pub fn replay_pending_inputs_from_db(
    db_pool: &DbPool,
    session_manager: &SessionManager,
    session_id: Uuid,
    sender: &ProxySender,
) -> usize {
    use crate::schema::pending_inputs;

    let mut conn = match db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            error!(
                "Failed to get DB connection for pending inputs replay: {}",
                e
            );
            return 0;
        }
    };

    let pending: Vec<crate::models::PendingInput> = match pending_inputs::table
        .filter(pending_inputs::session_id.eq(session_id))
        .order(pending_inputs::seq_num.asc())
        .load(&mut conn)
    {
        Ok(inputs) => inputs,
        Err(e) => {
            error!(
                "Failed to load pending inputs for session {}: {}",
                session_id, e
            );
            return 0;
        }
    };

    let mut replayed = 0;
    for input in pending {
        let content: serde_json::Value = match serde_json::from_str(&input.content) {
            Ok(v) => v,
            Err(e) => {
                warn!("Failed to parse pending input content: {}", e);
                continue;
            }
        };

        let (content, automated) = shared::PortalMessage::input_wire_parts(content);
        let msg = ServerToProxy::SequencedInput {
            session_id,
            seq: input.seq_num,
            content,
            automated,
            send_mode: parse_send_mode(&input.send_mode),
            reasoning_effort: input
                .reasoning_effort
                .as_deref()
                .and_then(parse_reasoning_effort),
            // Persisted with the row (#1236) so replay keeps delivery
            // tracking: the proxy's InputProgressAck still resolves the
            // browser's outbox entry, and the idempotency gate keeps
            // recognizing the id after a proxy reconnect.
            client_msg_id: input.client_msg_id,
        };

        if sender.send(msg).is_ok() {
            session_manager.mark_turn_input_delivered(session_id);
            replayed += 1;
        } else {
            warn!("Failed to send pending input to proxy, channel closed");
            break;
        }
    }

    if replayed > 0 {
        info!(
            "Replayed {} pending inputs to reconnected proxy for session {}",
            replayed, session_id
        );
    }

    replayed
}

fn parse_send_mode(value: &str) -> Option<SendMode> {
    match value {
        "normal" => Some(SendMode::Normal),
        "wiggum" => Some(SendMode::Wiggum),
        other => {
            warn!("Ignoring unknown pending input send_mode: {}", other);
            None
        }
    }
}

fn parse_reasoning_effort(value: &str) -> Option<shared::ReasoningEffort> {
    match value {
        "minimal" => Some(shared::ReasoningEffort::Minimal),
        "low" => Some(shared::ReasoningEffort::Low),
        "medium" => Some(shared::ReasoningEffort::Medium),
        "high" => Some(shared::ReasoningEffort::High),
        "xhigh" => Some(shared::ReasoningEffort::Xhigh),
        other => {
            warn!("Ignoring unknown pending input reasoning_effort: {}", other);
            None
        }
    }
}

/// Stable dependencies for handling one proxy-originated output frame.
#[derive(Clone, Copy)]
pub struct AgentOutputContext<'a> {
    pub session_manager: &'a SessionManager,
    pub session_key: &'a Option<SessionId>,
    pub db_session_id: Option<Uuid>,
    pub owner_id: Option<Uuid>,
    pub db_pool: &'a DbPool,
    pub notifications: &'a crate::push::NotificationSender,
    pub tx: &'a ProxySender,
    pub image_store: &'a crate::handlers::images::ImageStore,
}

/// Event-specific output payload from the proxy.
pub struct AgentOutputFrame {
    pub content: serde_json::Value,
    pub seq: Option<u64>,
    pub agent_type: AgentType,
}

/// Portal-authored events share the transport with every provider but are not
/// part of the Claude wire protocol. Never feed another provider's events into
/// Claude's diagnostic parser or task-token accounting. Parse failure is not a
/// delivery gate: raw content is still persisted and forwarded below.
fn parse_claude_event(
    agent_type: AgentType,
    content: &serde_json::Value,
) -> Option<Result<shared::ClaudeOutput, serde_json::Error>> {
    if agent_type != AgentType::Claude
        || content.get("type").and_then(|v| v.as_str()) == Some("portal")
    {
        return None;
    }
    Some(shared::ClaudeOutput::deserialize(content))
}

/// Handle agent output (both AgentOutput and SequencedOutput).
/// Broadcasts to web clients, deduplicates sequenced messages, stores in DB,
/// and sends acknowledgments.
struct OutputPublication {
    content: serde_json::Value,
    agent_type: AgentType,
    meta: Option<shared::PortalMeta>,
    created_at: Option<chrono::NaiveDateTime>,
    releases_edit_stack: bool,
    sender_info: Option<(Uuid, String)>,
    subagent_tokens_delta: i64,
    notify_reply: bool,
    work_activity: bool,
    scheduled_input: Option<i64>,
    scheduled_terminal: Option<bool>,
}

pub fn handle_agent_output(ctx: AgentOutputContext<'_>, frame: AgentOutputFrame) {
    use diesel::Connection;
    let seq = frame.seq;
    let Ok(mut conn) = ctx.db_pool.get() else {
        error!(
            "{}: output held without database connection",
            crate::markers::SECRET_REDACTION_FAILED
        );
        ctx.tx.cancel();
        return;
    };
    let publication = conn.transaction::<_, crate::errors::AppError, _>(|conn| {
        crate::secrets::redaction::lock_generation(conn)?;
        handle_agent_output_inner(ctx, frame, conn)
    });
    drop(conn);
    let effect = match publication {
        Ok(Some(effect)) => effect,
        Ok(None) => return,
        Err(_) => {
            error!(
                "{}: output held until durable sanitized commit",
                crate::markers::SECRET_REDACTION_FAILED
            );
            ctx.tx.cancel();
            return;
        }
    };
    if let Some(session_id) = ctx.db_session_id {
        if let Some(id) = effect.meta.as_ref().and_then(|meta| meta.message_id) {
            use crate::lane_summaries::{observe, request_text, Phase};
            if request_text(
                &effect.content,
                matches!(
                    effect.meta.as_ref().and_then(|m| m.source.as_ref()),
                    Some(shared::MessageSource::Agent { .. })
                ),
            )
            .is_some()
            {
                observe(
                    ctx.session_manager,
                    ctx.db_pool,
                    session_id,
                    Phase::Intent(id),
                );
            } else if effect.work_activity && !effect.releases_edit_stack {
                observe(ctx.session_manager, ctx.db_pool, session_id, Phase::Working);
            }
        }
        if let Some(sender) = &effect.sender_info {
            ctx.session_manager
                .consume_last_input_sender(session_id, sender);
        }
        if effect.subagent_tokens_delta != 0 {
            ctx.session_manager
                .add_subagent_tokens(session_id, effect.subagent_tokens_delta);
        }
        if effect.agent_type == AgentType::Claude && is_claude_compaction_boundary(&effect.content)
        {
            ctx.session_manager
                .edit_stack_compaction_boundary(session_id);
        }
        if effect.notify_reply {
            ctx.notifications
                .emit(crate::push::NotificationEvent::TurnComplete {
                    session_id,
                    session_name: String::new(),
                });
        }
        if let Some(seq) = seq {
            ctx.session_manager.record_ack_seq(session_id, seq);
            let _ = ctx.tx.send(ServerToProxy::OutputAck {
                session_id,
                ack_seq: seq,
            });
        }
        maybe_schedule_overloaded_retry(
            ctx.session_manager,
            ctx.session_key,
            session_id,
            ctx.db_pool,
            &effect.content,
            effect.created_at,
        );
    }
    let scheduled_report = ctx
        .db_session_id
        .filter(|id| seq.is_some() && ctx.session_manager.tracks_scheduled_run(*id))
        .and_then(|_| super::scheduled_report::from_output(effect.agent_type, &effect.content))
        .map(|(id, status, summary)| (id, status, summary.to_owned()));
    if let Some(key) = ctx.session_key {
        ctx.session_manager.broadcast_to_web_clients(
            key,
            ServerToClient::AgentOutput {
                content: effect.content,
                agent_type: effect.agent_type,
                meta: effect.meta,
            },
        );
    }
    if effect.releases_edit_stack {
        if let Some(session_id) = ctx.db_session_id {
            ctx.session_manager.mark_turn_finished(session_id);
            crate::lane_summaries::observe(
                ctx.session_manager,
                ctx.db_pool,
                session_id,
                crate::lane_summaries::Phase::Outcome,
            );
            let phase = ctx
                .session_manager
                .edit_stack_compaction_turn_ended(session_id);
            if effect.created_at.is_some() && ctx.session_key.is_some() {
                if phase == Some(CompactionPhase::AwaitingReminder) {
                    release_edit_stack_after_reminder_timeout(
                        ctx.db_pool.clone(),
                        ctx.session_manager.clone(),
                        session_id,
                    );
                }
                if crate::handlers::edit_stack::try_send_next_pending_edit_stack_item(
                    ctx.db_pool,
                    ctx.session_manager,
                    session_id,
                )
                .is_err()
                {
                    warn!("Could not promote queued work after sanitized output commit");
                }
            }
        }
    }
    if let Some(session_id) = ctx.db_session_id.filter(|_| seq.is_some()) {
        // Receipt persistence is independent of transcript publication.
        if let Some((id, status, summary)) = scheduled_report {
            let stored = ctx
                .db_pool
                .get()
                .map_err(crate::errors::AppError::from)
                .and_then(|mut conn| {
                    crate::scheduled_runs::record_report(
                        &mut conn,
                        session_id,
                        id,
                        status,
                        Some(&summary),
                    )
                });
            if stored.is_err() {
                warn!(
                    "{} session={session_id} run={id}",
                    crate::markers::SCHEDULED_REPORT_PERSIST_FAILED
                );
            }
        }
        if effect.scheduled_input.is_some() || effect.scheduled_terminal.is_some() {
            ctx.session_manager.observe_scheduled_output(
                session_id,
                effect.scheduled_input,
                effect.scheduled_terminal,
                ctx.db_pool,
            );
        }
    }
}

fn handle_agent_output_inner(
    ctx: AgentOutputContext<'_>,
    frame: AgentOutputFrame,
    conn: &mut diesel::PgConnection,
) -> Result<Option<OutputPublication>, crate::errors::AppError> {
    let AgentOutputContext {
        session_manager,
        session_key: _,
        db_session_id,
        owner_id,
        db_pool: _,
        notifications: _,
        tx,
        image_store,
    } = ctx;
    let AgentOutputFrame {
        content,
        seq,
        agent_type,
    } = frame;

    // Deduplicate sequenced messages before broadcasting
    if let (Some(session_id), Some(seq_num)) = (db_session_id, seq) {
        let last_ack = session_manager.last_ack_seq(session_id);

        if seq_num <= last_ack {
            info!(
                "Skipping duplicate message seq={} (last_ack={})",
                seq_num, last_ack
            );
            let _ = tx.send(ServerToProxy::OutputAck {
                session_id,
                ack_seq: seq_num,
            });
            return Ok(None);
        }
    }

    // Sanitize before diagnostic parsing, media extraction, storage or fanout.
    // Failure leaves sequenced output unacknowledged for replay after recovery.
    let content = if let Some(owner) = owner_id {
        let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
        let mut value = content;
        rules.redact_agent_json(&mut value);
        value
    } else {
        content
    };

    // Extract sender attribution for user-type messages (from last_input_sender, not injected into JSON)
    let role_str = content
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("assistant");
    let sender_info = if role_str == "user" {
        db_session_id.and_then(|sid| session_manager.peek_last_input_sender(sid))
    } else {
        None
    };

    let mut subagent_tokens_delta = 0;
    let mut notify_reply = false;
    let mut work_activity = false;
    // Claude task accounting applies only to Claude protocol events.
    match parse_claude_event(agent_type, &content) {
        Some(Ok(shared::ClaudeOutput::System(sys))) => {
            if sys.is_task_started() && sys.as_task_started().is_none() {
                warn!(
                    session_id = ?db_session_id,
                    "task_started message matched subtype but failed struct parse"
                );
            }
            if sys.is_task_progress() && sys.as_task_progress().is_none() {
                warn!(
                    session_id = ?db_session_id,
                    "task_progress message matched subtype but failed struct parse"
                );
            }
            if sys.is_task_notification() {
                match sys.as_task_notification() {
                    Some(notif) => {
                        // A sub-agent (Task tool) just finished. Its tokens
                        // aren't in the parent's `result.usage`, so fold the
                        // completed task's cumulative `total_tokens` into the
                        // session's running sub-agent total (see
                        // `SessionManager::subagent_tokens`). `task_notification`
                        // fires once per task, so summing is exact.
                        if let (Some(sid), Some(usage)) = (db_session_id, notif.usage.as_ref()) {
                            let _ = sid;
                            subagent_tokens_delta = usage.total_tokens as i64;
                        }
                    }
                    None => warn!(
                        session_id = ?db_session_id,
                        "task_notification message matched subtype but failed struct parse"
                    ),
                }
            }
        }
        Some(Err(e)) => {
            // Full payloads include tool output, source code and user text.
            // Keep diagnostics bounded; the original event remains in the transcript.
            let detail: String = e
                .to_string()
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect();
            warn!(session_id = ?db_session_id, error = %detail, "ClaudeOutput parse failed");
        }
        Some(Ok(_)) | None => {}
    }

    // Extract base64 images from portal messages and replace with URLs.
    // This keeps WebSocket messages small — browsers fetch images via HTTP.
    //
    // If we couldn't resolve a user_id we *skip* image extraction rather
    // than silently drop ownership: the original base64 just stays inline
    // in the broadcast (slower but correct), and nothing un-owned ever
    // lands in the cache.
    let mut content = match owner_id {
        Some(uid) => extract_portal_images(content, image_store, uid, db_session_id),
        None => content,
    };
    let scheduled_input = content
        .as_object_mut()
        .and_then(|obj| obj.remove(shared::SCHEDULED_INPUT_SEQUENCE))
        .and_then(|seq| seq.as_i64());
    let claude_retry = content
        .as_object_mut()
        .and_then(|obj| obj.remove(shared::CLAUDE_RESULT_WILL_RETRY))
        .is_some_and(|value| value == true);
    let normalized = normalize_output_content(content);
    let content = normalized.content;
    let releases_edit_stack = edit_stack_output_releases_next(agent_type.as_str(), &content);
    let scheduled_terminal = if releases_edit_stack
        && !claude_retry
        && db_session_id.is_some_and(|id| session_manager.tracks_scheduled_run(id))
    {
        scheduled_terminal(agent_type, &content)
    } else {
        None
    };
    // Insert the message FIRST so the live broadcast's `meta` carries the
    // server-assigned `created_at` the historical-read path would surface
    // (closes #784 — silent data-loss on reconnect when the frontend used
    // `Date.now()` as the replay watermark). If the insert fails we broadcast
    // without `meta` rather than dropping the message (the frontend keeps its
    // prior watermark and a future message heals it).
    // Typed portal sidecar for the live broadcast, derived from the persisted
    // row's columns (#portal-meta). `None` when the insert didn't run/failed.
    let mut broadcast_meta: Option<shared::PortalMeta> = None;
    // Server timestamp of the just-inserted row, used by the overload
    // auto-retry to detect whether a human has responded since a failed turn.
    let mut inserted_created_at: Option<chrono::NaiveDateTime> = None;
    if let Some((session_id, owner_user_id)) = db_session_id.zip(owner_id) {
        use crate::schema::{messages, sessions};

        let role = shared::MessageRole::from_type_str(
            content
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or("assistant"),
        );

        // Use actual sender's user_id for user messages, fall back to session owner
        let actual_user_id = sender_info
            .as_ref()
            .map(|(id, _)| *id)
            .unwrap_or(owner_user_id);

        let new_message = crate::models::NewMessage {
            session_id,
            role: role.to_string(),
            content: content.to_string(),
            user_id: actual_user_id,
            agent_type: agent_type.as_str().to_string(),
            provenance_kind: normalized.provenance_kind.clone(),
            provenance_session_id: normalized.provenance_session_id,
            provenance_agent_type: normalized.provenance_agent_type.clone(),
        };

        let inserted = diesel::insert_into(messages::table)
            .values(&new_message)
            .get_result::<crate::models::Message>(conn)?;
        inserted_created_at = Some(inserted.created_at);
        let activity = crate::handlers::session_activity::activity_signal(
            agent_type.as_str(),
            &inserted.role,
            &inserted.content,
        );
        work_activity = activity == Some(shared::api::SessionActivityState::Busy);
        if activity == Some(shared::api::SessionActivityState::Idle) {
            // Attention is part of this fenced transaction: failure must
            // abort output, rather than log and continue with partial state.
            notify_reply = crate::handlers::attention::record_reply(conn, &inserted)?;
        }
        broadcast_meta =
            Some(inserted.portal_meta(sender_info.as_ref().map(|(_, name)| name.clone())));

        if role == shared::MessageRole::Result {
            let subagent_tokens = session_manager.subagent_tokens(session_id);
            super::claude_cost::record_result_metadata(conn, session_id, &content, subagent_tokens)
                .inspect_err(|error| {
                    error!(
                        "{}: session {}: {}",
                        crate::markers::COST_ACCOUNTING_PERSIST_FAILED,
                        session_id,
                        error
                    );
                })?;
        } else {
            // An archive in progress may already have selected its messages.
            // A shared probe against its advisory key lets us skip clock
            // writes only when the archive has yet to start or has finished.
            // Never wait for the archive on the output path.
            use diesel::sql_types::{Bool, Text, Timestamp};
            let session = sessions::table.find(session_id).filter(
                diesel::dsl::sql::<Bool>(
                    "(last_activity <= statement_timestamp() - INTERVAL '15 seconds' \
                     OR archived_at >= last_activity \
                     OR NOT pg_try_advisory_xact_lock_shared(hashtextextended(",
                )
                .bind::<Text, _>(crate::secrets::expunge::archive_session_lock_key(
                    session_id,
                ))
                .sql(", 0)) OR ")
                .bind::<Bool, _>(releases_edit_stack)
                .sql(")"),
            );
            diesel::update(session)
                .set(sessions::last_activity.eq(diesel::dsl::sql::<Timestamp>(
                    "GREATEST(last_activity, statement_timestamp())",
                )))
                .execute(conn)?;
        }
    }

    Ok(Some(OutputPublication {
        content,
        agent_type,
        meta: broadcast_meta,
        created_at: inserted_created_at,
        releases_edit_stack,
        sender_info,
        subagent_tokens_delta,
        notify_reply,
        work_activity,
        scheduled_input,
        scheduled_terminal,
    }))
}

/// How long to wait for the reminder turn the proxy injects after a
/// compaction before dispatching the next edit-stack item anyway.
const EDIT_STACK_REMINDER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn is_claude_compaction_boundary(content: &serde_json::Value) -> bool {
    if content.get("type").and_then(|value| value.as_str()) != Some("system") {
        return false;
    }
    serde_json::from_value::<shared::SystemMessage>(content.clone())
        .is_ok_and(|sys| shared::is_compaction_boundary(&sys))
}

/// The edit-stack queue holds while the post-compaction reminder turn runs.
/// If that turn never produces a result (injection failed), release the queue
/// after a timeout instead of stalling it.
fn release_edit_stack_after_reminder_timeout(
    db_pool: DbPool,
    session_manager: SessionManager,
    session_id: Uuid,
) {
    tokio::spawn(async move {
        tokio::time::sleep(EDIT_STACK_REMINDER_TIMEOUT).await;
        if !session_manager.edit_stack_compaction_reminder_timed_out(session_id) {
            return;
        }
        warn!(
            "No reminder turn after compaction in session {}; releasing the edit stack",
            session_id
        );
        if let Err(err) = crate::handlers::edit_stack::try_send_next_pending_edit_stack_item(
            &db_pool,
            &session_manager,
            session_id,
        ) {
            warn!(
                "Could not promote next edit-stack item after compaction for session {}: {:?}",
                session_id, err
            );
        }
    });
}

fn scheduled_terminal(agent_type: AgentType, content: &serde_json::Value) -> Option<bool> {
    let kind = content.get("type").and_then(serde_json::Value::as_str);
    match agent_type {
        AgentType::Claude if kind == Some("result") => {
            let result = crate::provider::claude::ResultDetails::decode(content).ok()?;
            if result.is_error {
                let text = format!(
                    "{}\n{}",
                    result.result.as_deref().unwrap_or(""),
                    result.errors.join("\n")
                );
                if super::continuations::is_transient_overload(&text, result.api_error_status) {
                    return None;
                }
            }
            Some(result.is_error)
        }
        AgentType::Codex if kind == Some("turn.failed") => Some(true),
        AgentType::Codex if kind == Some("turn.completed") => {
            Some(content.get("status")?.as_str()? != "completed")
        }
        AgentType::Muse => match content.get("payload_type")?.as_str()? {
            "run.terminal.completed" => Some(false),
            kind if kind.starts_with("run.terminal.") => Some(true),
            _ => None,
        },
        AgentType::Antigravity if kind == Some("antigravity_turn_completed") => {
            content.get("is_error")?.as_bool()
        }
        _ => None,
    }
}

fn edit_stack_output_releases_next(agent_type: &str, content: &serde_json::Value) -> bool {
    let kind = content.get("type").and_then(|value| value.as_str());
    match agent_type {
        "claude" => matches!(kind, Some("result" | "error")),
        "codex" => match kind {
            Some("turn.completed" | "turn.failed") => true,
            Some("error") => {
                serde_json::from_value::<shared::codex_errors::CodexErrorDetails>(content.clone())
                    .map(|error| !error.will_retry)
                    .unwrap_or(true)
            }
            _ => false,
        },
        "muse" => content
            .get("payload_type")
            .and_then(|value| value.as_str())
            .is_some_and(|kind| kind.starts_with("run.terminal.")),
        "antigravity" => matches!(kind, Some("antigravity_turn_completed")),
        _ => matches!(
            kind,
            Some(
                "result"
                    | "turn.completed"
                    | "turn.failed"
                    | "antigravity_turn_completed"
                    | "error"
            )
        ),
    }
}

/// Detection point for the transient-529-overload auto-retry. Parses the
/// `Result` frame with the typed `claude_codes::io::ResultMessage`, and only
/// when it is an error matching the conservative overload signature does it hand
/// off to the continuation machinery. `result_created_at` is the server
/// timestamp of the stored `Result` row (`None` if the insert failed — then we
/// skip, since the "human already responded" guard has no baseline).
fn maybe_schedule_overloaded_retry(
    session_manager: &SessionManager,
    session_key: &Option<SessionId>,
    session_id: Uuid,
    db_pool: &DbPool,
    content: &serde_json::Value,
    result_created_at: Option<chrono::NaiveDateTime>,
) {
    let Some(result_created_at) = result_created_at else {
        return;
    };
    let Ok(result) = crate::provider::claude::ResultDetails::decode(content) else {
        return;
    };
    if !result.is_error {
        return;
    }
    // The error text lives in `result` and/or `errors`; join both so the
    // matcher sees whatever the CLI populated.
    let mut text = result.result.unwrap_or_default();
    if !result.errors.is_empty() {
        text.push('\n');
        text.push_str(&result.errors.join("\n"));
    }
    if !super::continuations::is_transient_overload(&text, result.api_error_status) {
        return;
    }
    super::continuations::schedule_overloaded_retry(
        session_manager,
        db_pool,
        session_key,
        session_id,
        result_created_at,
    );
}

struct NormalizedOutputContent {
    content: serde_json::Value,
    provenance_kind: Option<String>,
    provenance_session_id: Option<Uuid>,
    provenance_agent_type: Option<String>,
}

fn normalize_output_content(content: serde_json::Value) -> NormalizedOutputContent {
    let base = NormalizedOutputContent {
        content,
        provenance_kind: None,
        provenance_session_id: None,
        provenance_agent_type: None,
    };

    let Ok(portal) = serde_json::from_value::<PortalMessage>(base.content.clone()) else {
        return base;
    };
    let [PortalContent::AgentMessage {
        from_agent_type,
        from_session_id,
        text,
    }] = portal.content.as_slice()
    else {
        return base;
    };
    let Ok(from_session_id) = from_session_id.parse::<Uuid>() else {
        return base;
    };

    // Move the inter-agent attribution into the provenance columns; the
    // frontend renders the "Message from …" card from the typed `meta.source`
    // derived from these (see docs/PORTAL_META_SIDECAR.md).
    NormalizedOutputContent {
        content: PortalMessage::text(text.clone()).to_json(),
        provenance_kind: Some("inter_agent".to_string()),
        provenance_session_id: Some(from_session_id),
        provenance_agent_type: Some(from_agent_type.clone()),
    }
}

/// If the content is a portal message with base64 image data, extract the image
/// into the store and replace the data field with a URL path.
///
/// `inserting_user_id` is the session owner (looked up by the caller). Stored
/// images are bound to that user + the optional `session_id` so the
/// `/api/images/{id}` route can gate fetches by ownership/membership (#786).
fn extract_portal_images(
    mut content: serde_json::Value,
    image_store: &crate::handlers::images::ImageStore,
    inserting_user_id: Uuid,
    session_id: Option<Uuid>,
) -> serde_json::Value {
    // Only process portal messages
    if content.get("type").and_then(|t| t.as_str()) != Some("portal") {
        return content;
    }

    let Some(content_array) = content.get_mut("content").and_then(|c| c.as_array_mut()) else {
        return content;
    };

    for item in content_array.iter_mut() {
        if item.get("type").and_then(|t| t.as_str()) != Some("image") {
            continue;
        }

        let media_type = item
            .get("media_type")
            .and_then(|m| m.as_str())
            .unwrap_or("image/png")
            .to_string();

        let Some(data_str) = item.get("data").and_then(|d| d.as_str()) else {
            continue;
        };

        // Only extract images larger than 64KB base64 (roughly 48KB decoded)
        if data_str.len() < 65536 {
            continue;
        }

        if let Some(id) =
            image_store.store_base64(&media_type, data_str, inserting_user_id, session_id)
        {
            let url = format!("/api/images/{}", id);
            item["data"] = serde_json::Value::String(url);
            item["source_type"] = serde_json::Value::String("url".to_string());
        }
    }

    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_compaction_boundary_is_detected() {
        let boundary = serde_json::json!({
            "type": "system",
            "subtype": "compact_boundary",
            "session_id": "s",
            "uuid": "u",
            "compact_metadata": {"trigger": "manual", "pre_tokens": 120000}
        });
        assert!(is_claude_compaction_boundary(&boundary));
        let init = serde_json::json!({"type": "system", "subtype": "init", "session_id": "s"});
        assert!(!is_claude_compaction_boundary(&init));
        let result = serde_json::json!({"type": "result", "subtype": "success"});
        assert!(!is_claude_compaction_boundary(&result));
    }

    #[test]
    fn parse_send_mode_accepts_persisted_wire_values() {
        assert_eq!(parse_send_mode("normal"), Some(SendMode::Normal));
        assert_eq!(parse_send_mode("wiggum"), Some(SendMode::Wiggum));
        assert_eq!(parse_send_mode("unknown"), None);
    }

    #[test]
    fn parse_reasoning_effort_accepts_persisted_wire_values() {
        assert_eq!(
            parse_reasoning_effort("minimal"),
            Some(shared::ReasoningEffort::Minimal)
        );
        assert_eq!(
            parse_reasoning_effort("low"),
            Some(shared::ReasoningEffort::Low)
        );
        assert_eq!(
            parse_reasoning_effort("medium"),
            Some(shared::ReasoningEffort::Medium)
        );
        assert_eq!(
            parse_reasoning_effort("high"),
            Some(shared::ReasoningEffort::High)
        );
        assert_eq!(
            parse_reasoning_effort("xhigh"),
            Some(shared::ReasoningEffort::Xhigh)
        );
        assert_eq!(parse_reasoning_effort("unknown"), None);
    }

    #[test]
    fn claude_validation_is_scoped_to_its_provider_not_the_shared_transport() {
        for provider in [AgentType::Codex, AgentType::Muse, AgentType::Antigravity] {
            for kind in [
                "thread.started",
                "item.started",
                "item.completed",
                "turn/diff/updated",
                "turn.completed",
                "user",
            ] {
                assert!(parse_claude_event(provider, &serde_json::json!({"type": kind})).is_none());
            }
        }
        let portal = PortalMessage::text("Session started".to_string()).to_json();
        assert!(parse_claude_event(AgentType::Claude, &portal).is_none());
        // Real malformed Claude frames still produce a diagnostic.
        assert!(
            parse_claude_event(AgentType::Claude, &serde_json::json!({"type": "user"}))
                .unwrap()
                .is_err()
        );
    }

    /// Guards the wire contract the sub-agent token fold relies on: a
    /// `task_notification` system message must parse and expose
    /// `usage.total_tokens`. If the SDK reshapes this, the fold silently stops
    /// counting — so pin it.
    #[test]
    fn task_notification_exposes_total_tokens() {
        let content = serde_json::json!({
            "type": "system",
            "subtype": "task_notification",
            "session_id": "s1",
            "task_id": "t1",
            "status": "completed",
            "summary": "done",
            "usage": { "duration_ms": 1000, "tool_uses": 3, "total_tokens": 68694 }
        });
        let parsed = parse_claude_event(AgentType::Claude, &content)
            .expect("Claude event")
            .expect("parses as ClaudeOutput");
        let shared::ClaudeOutput::System(sys) = parsed else {
            panic!("expected a system message");
        };
        assert!(sys.is_task_notification());
        let notif = sys
            .as_task_notification()
            .expect("task_notification struct parse");
        assert_eq!(notif.usage.expect("usage present").total_tokens, 68694);
    }

    #[test]
    fn normalize_output_content_moves_agent_message_attribution_to_origin() {
        let sender = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let content = PortalMessage::agent_message(
            "claude".to_string(),
            sender.to_string(),
            "hello from peer".to_string(),
        )
        .to_json();

        let normalized = normalize_output_content(content);

        assert_eq!(normalized.provenance_kind.as_deref(), Some("inter_agent"));
        assert_eq!(normalized.provenance_session_id, Some(sender));
        assert_eq!(normalized.provenance_agent_type.as_deref(), Some("claude"));
        assert_eq!(normalized.content["type"], "portal");
        assert_eq!(normalized.content["content"][0]["type"], "text");
        assert_eq!(normalized.content["content"][0]["text"], "hello from peer");
    }

    /// Anything that isn't a single, well-formed AgentMessage must pass through
    /// untouched — no provenance, content byte-identical. A bug here would
    /// either drop a normal message's body or fabricate bogus inter-agent
    /// provenance on it.
    fn assert_passthrough(content: serde_json::Value) {
        let normalized = normalize_output_content(content.clone());
        assert_eq!(normalized.content, content);
        assert!(normalized.provenance_kind.is_none());
        assert!(normalized.provenance_session_id.is_none());
        assert!(normalized.provenance_agent_type.is_none());
    }

    #[test]
    fn normalize_passthrough_for_non_portal_json() {
        assert_passthrough(serde_json::json!({"type": "assistant", "text": "hi"}));
        assert_passthrough(serde_json::json!("a bare string"));
    }

    #[test]
    fn normalize_passthrough_for_non_agent_message_portal() {
        assert_passthrough(PortalMessage::text("just text".to_string()).to_json());
    }

    #[test]
    fn normalize_passthrough_when_session_id_is_not_a_uuid() {
        // A malformed from_session_id must NOT be promoted to inter-agent
        // provenance — fall back to passthrough rather than corrupting origin.
        assert_passthrough(
            PortalMessage::agent_message(
                "codex".to_string(),
                "not-a-uuid".to_string(),
                "hello".to_string(),
            )
            .to_json(),
        );
    }

    #[test]
    fn edit_stack_release_predicate_only_accepts_terminal_turn_frames() {
        assert!(edit_stack_output_releases_next(
            "claude",
            &serde_json::json!({"type": "result"})
        ));
        assert!(edit_stack_output_releases_next(
            "codex",
            &serde_json::json!({"type": "turn.completed"})
        ));
        assert!(edit_stack_output_releases_next(
            "muse",
            &serde_json::json!({"type": "muse_record", "payload_type": "run.terminal.completed"})
        ));

        assert!(!edit_stack_output_releases_next(
            "claude",
            &serde_json::json!({"type": "assistant"})
        ));
        assert!(!edit_stack_output_releases_next(
            "codex",
            &serde_json::json!({"type": "thread.started"})
        ));
        assert!(!edit_stack_output_releases_next(
            "codex",
            &serde_json::json!({"type":"error","message":"retry","willRetry":true})
        ));
        assert!(edit_stack_output_releases_next(
            "codex",
            &serde_json::json!({"type":"error","message":"terminal","willRetry":false})
        ));
        assert!(!edit_stack_output_releases_next(
            "muse",
            &serde_json::json!({"type": "muse_record", "payload_type": "tool.result"})
        ));
    }
}

#[cfg(test)]
mod attention_delivery_tests {
    #[tokio::test]
    async fn codex_and_claude_completions_reach_attention_and_push_once() {
        use super::{handle_agent_output, AgentOutputContext, AgentOutputFrame};
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "attention");
        let state = crate::test_support::test_app_state(pool.clone());
        for (agent, json) in [
            (
                shared::AgentType::Codex,
                r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1,"cached_input_tokens":0}}"#,
            ),
            (
                shared::AgentType::Claude,
                r#"{"type":"result","subtype":"success","result":"Done"}"#,
            ),
        ] {
            let session = crate::test_support::insert_session(&mut conn, user.id, "agent");
            let (notifications, mut rx) = crate::push::channel();
            let (tx, _rx) = crate::handlers::websocket::session_manager::conn_channel(16);
            for _ in 0..2 {
                handle_agent_output(
                    AgentOutputContext {
                        session_manager: &state.session_manager,
                        session_key: &Some(session.id.into()),
                        db_session_id: Some(session.id),
                        owner_id: Some(session.user_id),
                        db_pool: &pool,
                        notifications: &notifications,
                        tx: &tx,
                        image_store: &state.image_store,
                    },
                    AgentOutputFrame {
                        content: serde_json::from_str(json).unwrap(),
                        seq: Some(1),
                        agent_type: agent,
                    },
                );
            }
            assert!(
                matches!(rx.try_recv().unwrap(),crate::push::NotificationEvent::TurnComplete {session_id,..} if session_id==session.id)
            );
            assert!(
                rx.try_recv().is_err(),
                "duplicate output must not send another push"
            );
        }
    }
}

#[cfg(test)]
mod secret_tests;
