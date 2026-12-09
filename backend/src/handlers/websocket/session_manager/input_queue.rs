//! Shared enqueue path for session input.
//!
//! Both the web-client input handler (`handle_web_input`) and the
//! agent-messaging send endpoint (`agent_comms::send_agent_message`) route a
//! message into a session through here, so they can't drift in their
//! seq/persist/deliver semantics. (They previously had two copies of this
//! logic with *different* error handling — one swallowed DB errors, one `?`'d
//! them — which is why a single write fault 500'd one path and was silent on
//! the other.)
//!
//! Sequence allocation and sanitized pending-input insertion commit together.
//! Only a durable accepted input is handed to the live proxy; a database or
//! redaction failure is explicitly rejected rather than forwarded as plaintext.

use diesel::prelude::*;
use shared::{ReasoningEffort, SendMode, ServerToProxy};
use tracing::error;
use uuid::Uuid;

use crate::markers::{INPUT_SEQ_BUMP_FAILED, PENDING_INPUT_PERSIST_FAILED};

use crate::db::DbPool;
use crate::models::NewPendingInput;

use super::pending_queue::Sent;
use super::SessionManager;
use crate::handlers::websocket::continuations::{self, ContinuationClaim, ContinuationInput};

#[derive(Clone, Copy)]
enum InputOperation {
    Scheduled(super::ScheduledInputRun),
    Continuation(ContinuationInput),
}

/// Outcome of [`SessionManager::enqueue_input`].
pub(crate) struct EnqueueOutcome {
    /// Durable sequence number assigned (0 when input was rejected).
    pub seq: i64,
    /// Whether the message was handed off: to the live proxy, or held in
    /// memory for it to receive on reconnect.
    pub delivered: bool,
    /// Whether it was handed to a connected proxy's channel now. Receipt is
    /// only known from the proxy's `ProxyReceived` / `AgentAccepted` acks.
    pub live: bool,
    /// Whether the pending-input row was persisted. `false` ⇒ it won't replay
    /// if the proxy reconnects; logged as `PENDING_INPUT_PERSIST_FAILED`.
    pub persisted: bool,
    /// Whether the input is durably queued for replay: a real sequence was
    /// allocated and its sanitized row committed in the same transaction.
    pub durable: bool,
}

pub(crate) struct EnqueueInput {
    pub content: serde_json::Value,
    pub send_mode: Option<SendMode>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub client_msg_id: Option<Uuid>,
}

impl SessionManager {
    /// Commit a fenced, sanitized input and sequence before forwarding it.
    /// Failed persistence never becomes an unsequenced raw-content fallback.
    pub(crate) fn enqueue_input(
        &self,
        db_pool: &DbPool,
        session_key: &str,
        session_id: Uuid,
        input: EnqueueInput,
    ) -> EnqueueOutcome {
        self.enqueue_input_with_run(db_pool, session_key, session_id, input, None)
    }

    pub(crate) fn enqueue_input_with_run(
        &self,
        db_pool: &DbPool,
        session_key: &str,
        session_id: Uuid,
        input: EnqueueInput,
        scheduled_run: Option<super::ScheduledInputRun>,
    ) -> EnqueueOutcome {
        self.enqueue_operation(
            db_pool,
            session_key,
            session_id,
            input,
            scheduled_run.map(InputOperation::Scheduled),
        )
        .unwrap_or(EnqueueOutcome {
            seq: 0,
            delivered: false,
            live: false,
            persisted: false,
            durable: false,
        })
    }

    pub(in crate::handlers::websocket) fn enqueue_continuation(
        &self,
        db_pool: &DbPool,
        session_id: Uuid,
        continuation: ContinuationInput,
    ) -> Result<EnqueueOutcome, crate::errors::AppError> {
        self.enqueue_operation(
            db_pool,
            &session_id.to_string(),
            session_id,
            EnqueueInput {
                content: serde_json::Value::Null,
                send_mode: None,
                reasoning_effort: None,
                client_msg_id: None,
            },
            Some(InputOperation::Continuation(continuation)),
        )
    }

    fn enqueue_operation(
        &self,
        db_pool: &DbPool,
        session_key: &str,
        session_id: Uuid,
        input: EnqueueInput,
        operation: Option<InputOperation>,
    ) -> Result<EnqueueOutcome, crate::errors::AppError> {
        use crate::schema::{pending_inputs, sessions};
        const RUN_CLOSING: &str = "Scheduled run is closing";
        const RUN_REPLACED: &str = "Scheduled run is no longer current";

        let EnqueueInput {
            content,
            send_mode,
            reasoning_effort,
            client_msg_id,
        } = input;

        let scheduled_run = match operation {
            Some(InputOperation::Scheduled(run)) => Some(run),
            _ => None,
        };
        let continuation = match operation {
            Some(InputOperation::Continuation(input)) => Some(input),
            _ => None,
        };

        let stored = (|| -> Result<(i64, Option<serde_json::Value>), crate::errors::AppError> {
            let mut conn = db_pool.get()?;
            conn.transaction(|conn| {
                crate::secrets::redaction::lock_generation(conn)?;
                let mut content = content;
                let owner = if let Some(input) = continuation {
                    let (owner, launcher, paused) = sessions::table
                        .find(session_id)
                        .select((sessions::user_id, sessions::launcher_id, sessions::paused))
                        .for_update()
                        .first::<(Uuid, Option<Uuid>, bool)>(conn)
                        .optional()?
                        .ok_or(crate::errors::AppError::NotFound("continuation session"))?;
                    if owner != input.user_id || launcher != Some(input.launcher_id) {
                        return Err(crate::errors::AppError::Forbidden);
                    }
                    match continuations::claim_input(conn, input, session_id)? {
                        ContinuationClaim::AlreadyApplied(seq) => return Ok((seq, None)),
                        ContinuationClaim::Apply(prompt) => {
                            if paused {
                                return Err(crate::errors::AppError::Forbidden);
                            }
                            content = shared::PortalMessage::automated_prompt(prompt).to_json();
                        }
                    }
                    owner
                } else {
                    sessions::table
                        .find(session_id)
                        .select(sessions::user_id)
                        .first::<Uuid>(conn)?
                };
                let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
                rules.redact_agent_json(&mut content);
                let seq = diesel::update(sessions::table.find(session_id))
                    .set((
                        sessions::input_seq.eq(sessions::input_seq + 1),
                        sessions::last_messaged_at.eq(diesel::dsl::now),
                    ))
                    .returning(sessions::input_seq)
                    .get_result::<i64>(conn)
                    .map_err(|error| {
                        error!("{INPUT_SEQ_BUMP_FAILED} session={session_id}");
                        crate::errors::AppError::from(error)
                    })?;
                if let Some(run) = scheduled_run {
                    if crate::scheduled_runs::open_run_id(conn, owner, session_id)? != Some(run.id)
                    {
                        return Err(crate::errors::AppError::Conflict(RUN_REPLACED));
                    }
                    self.replace_scheduled_run(session_id, run.launcher, run.id);
                }
                if self.scheduled_run_is_closing(session_id) {
                    return Err(crate::errors::AppError::Conflict(RUN_CLOSING));
                }
                let track_run = if let Some(run) = scheduled_run {
                    // A resumed process may already be handling a prompt
                    // replayed from its previous lifetime. Its terminal must
                    // never be used as evidence for the new scheduled prompt.
                    let older_pending = diesel::select(diesel::dsl::exists(
                        pending_inputs::table.filter(pending_inputs::session_id.eq(session_id)),
                    ))
                    .get_result::<bool>(conn)?;
                    (!older_pending && !self.is_turn_active(session_id)).then_some(run)
                } else {
                    None
                };
                let row = NewPendingInput {
                    session_id,
                    seq_num: seq,
                    content: serde_json::to_string(&content).map_err(|_| {
                        crate::errors::AppError::Internal("Cannot encode sanitized input".into())
                    })?,
                    send_mode: send_mode.unwrap_or_default().as_str().to_owned(),
                    client_msg_id,
                    reasoning_effort: reasoning_effort.map(|effort| effort.as_str().to_owned()),
                };
                diesel::insert_into(pending_inputs::table)
                    .values(row)
                    .execute(conn)?;
                if let Some(run) = track_run {
                    self.track_scheduled_input(session_id, run, seq);
                }
                if let Some(input) = continuation {
                    continuations::commit_input(conn, input, seq)?;
                }
                Ok((seq, Some(content)))
            })
        })();
        let (seq, content) = match stored {
            Ok(stored) => stored,
            Err(error) => {
                if !matches!(
                    error,
                    crate::errors::AppError::Conflict(RUN_CLOSING | RUN_REPLACED)
                        | crate::errors::AppError::Forbidden
                        | crate::errors::AppError::NotFound(_)
                ) {
                    error!("{PENDING_INPUT_PERSIST_FAILED}: input rejected before delivery for session {session_id}");
                    error!(
                        "{}: input requires a durable sanitized commit",
                        crate::markers::SECRET_REDACTION_FAILED
                    );
                }
                return Err(error);
            }
        };

        let Some(content) = content else {
            return Ok(EnqueueOutcome {
                seq,
                delivered: false,
                live: false,
                persisted: true,
                durable: true,
            });
        };
        if let Some(input) = continuation {
            continuations::broadcast_applied(self, session_id, input.id);
        }

        self.mark_turn_input_delivered(session_id);
        let (content, automated) = shared::PortalMessage::input_wire_parts(content);
        let sent = if seq > 0 {
            self.send_or_queue(
                session_key,
                ServerToProxy::SequencedInput {
                    session_id,
                    seq,
                    content,
                    automated,
                    send_mode,
                    reasoning_effort,
                    client_msg_id,
                },
            )
        } else {
            self.send_or_queue(
                session_key,
                ServerToProxy::AgentInput {
                    content,
                    automated,
                    send_mode,
                    reasoning_effort,
                },
            )
        };

        Ok(EnqueueOutcome {
            seq,
            delivered: true,
            live: sent == Sent::Live,
            persisted: true,
            durable: true,
        })
    }
}
