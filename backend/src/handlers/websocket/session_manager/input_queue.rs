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
use crate::scheduled_runs::ScheduledInputOperation;

use super::SessionManager;
use crate::handlers::websocket::continuations::{self, ContinuationClaim, ContinuationInput};

#[derive(Clone, Copy)]
enum InputOperation {
    Scheduled(super::ScheduledInputRun, Option<ScheduledInputOperation>),
    Continuation(ContinuationInput),
}

/// Outcome of [`SessionManager::enqueue_input`].
pub(crate) struct EnqueueOutcome {
    /// Durable sequence number assigned (0 when input was rejected).
    pub seq: i64,
    /// Whether the message was handed off: to the live proxy, or held in
    /// the durable queue for it to receive on reconnect.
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

pub(crate) struct StoredInput {
    session_id: Uuid,
    seq: i64,
    input: EnqueueInput,
    track_run: Option<super::ScheduledInputRun>,
}

const RUN_CLOSING: &str = "Scheduled run is closing";
const RUN_REPLACED: &str = "Scheduled run is no longer current";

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
            scheduled_run.map(|run| InputOperation::Scheduled(run, None)),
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
                client_msg_id: Some(continuation.id),
            },
            Some(InputOperation::Continuation(continuation)),
        )
    }

    pub(in crate::handlers::websocket) fn enqueue_scheduled_firing(
        &self,
        db_pool: &DbPool,
        mut input: EnqueueInput,
        run: super::ScheduledInputRun,
        operation: ScheduledInputOperation,
    ) -> Result<EnqueueOutcome, crate::errors::AppError> {
        input.client_msg_id = Some(operation.id);
        self.enqueue_operation(
            db_pool,
            &operation.session.to_string(),
            operation.session,
            input,
            Some(InputOperation::Scheduled(run, Some(operation))),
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
        use crate::schema::sessions;

        let stored = (|| -> Result<_, crate::errors::AppError> {
            let mut conn = db_pool.get()?;
            conn.transaction(|conn| {
                let mut input = input;
                let mut scheduled = None;
                let mut continuation = None;
                let mut firing = None;
                match operation {
                    Some(InputOperation::Continuation(request)) => {
                        crate::secrets::redaction::lock_generation(conn)?;
                        let (owner, launcher, paused) = sessions::table
                            .find(session_id)
                            .select((sessions::user_id, sessions::launcher_id, sessions::paused))
                            .for_update()
                            .first::<(Uuid, Option<Uuid>, bool)>(conn)
                            .optional()?
                            .ok_or(crate::errors::AppError::NotFound("continuation session"))?;
                        if owner != request.user_id || launcher != Some(request.launcher_id) {
                            return Err(crate::errors::AppError::Forbidden);
                        }
                        match continuations::claim_input(conn, request, session_id)? {
                            ContinuationClaim::AlreadyApplied(seq) => return Ok((seq, None)),
                            ContinuationClaim::Apply(prompt) => {
                                if paused {
                                    return Err(crate::errors::AppError::Forbidden);
                                }
                                input.content =
                                    shared::PortalMessage::automated_prompt(prompt).to_json();
                            }
                        }
                        continuation = Some(request);
                    }
                    Some(InputOperation::Scheduled(run, request)) => {
                        if let Some(request) = request {
                            crate::secrets::redaction::lock_generation(conn)?;
                            let (owner, launcher, paused) = sessions::table
                                .find(session_id)
                                .select((
                                    sessions::user_id,
                                    sessions::launcher_id,
                                    sessions::paused,
                                ))
                                .for_update()
                                .first::<(Uuid, Option<Uuid>, bool)>(conn)
                                .optional()?
                                .ok_or(crate::errors::AppError::NotFound("scheduled session"))?;
                            if owner != request.user || launcher != Some(request.launcher) || paused
                            {
                                return Err(crate::errors::AppError::Forbidden);
                            }
                            if let Some(seq) = request.receipt(conn)? {
                                return Ok((seq, None));
                            }
                            if !request.lock_open_run(conn)? {
                                return Err(crate::errors::AppError::Conflict(RUN_REPLACED));
                            }
                            firing = Some(request);
                        }
                        scheduled = Some(run);
                    }
                    None => {}
                }
                let stored = self.store_input(conn, session_id, input, scheduled)?;
                if let Some(request) = firing {
                    if !request.commit(conn, stored.seq)? {
                        return Err(crate::errors::AppError::Forbidden);
                    }
                }
                if let Some(request) = continuation {
                    continuations::commit_input(conn, request, stored.seq)?;
                }
                Ok((stored.seq, Some(stored)))
            })
        })();
        let stored = match stored {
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

        let (seq, staged) = stored;
        let Some(staged) = staged else {
            return Ok(EnqueueOutcome {
                seq,
                delivered: false,
                live: false,
                persisted: true,
                durable: true,
            });
        };
        if let Some(InputOperation::Continuation(request)) = operation {
            continuations::broadcast_applied(self, session_id, request.id);
        }
        Ok(self.deliver_stored_input(session_key, staged))
    }

    /// Stage sanitized input inside the caller's transaction. Group edits
    /// commit roster changes and all recipient reminders together.
    pub(crate) fn store_input(
        &self,
        conn: &mut PgConnection,
        session_id: Uuid,
        mut input: EnqueueInput,
        scheduled_run: Option<super::ScheduledInputRun>,
    ) -> Result<StoredInput, crate::errors::AppError> {
        use crate::schema::{pending_inputs, sessions};
        crate::secrets::redaction::lock_generation(conn)?;
        let owner = sessions::table
            .find(session_id)
            .select(sessions::user_id)
            .first::<Uuid>(conn)?;
        let rules = crate::secrets::redaction::snapshot_for_user(conn, owner)?;
        rules.redact_agent_json(&mut input.content);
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
            if crate::scheduled_runs::open_run_id(conn, owner, session_id)? != Some(run.id) {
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
            content: serde_json::to_string(&input.content).map_err(|_| {
                crate::errors::AppError::Internal("Cannot encode sanitized input".into())
            })?,
            send_mode: input.send_mode.unwrap_or_default().as_str().to_owned(),
            client_msg_id: input.client_msg_id,
            reasoning_effort: input
                .reasoning_effort
                .map(|effort| effort.as_str().to_owned()),
        };
        diesel::insert_into(pending_inputs::table)
            .values(row)
            .execute(conn)?;
        Ok(StoredInput {
            session_id,
            seq,
            input,
            track_run,
        })
    }

    /// Forward only after the transaction that staged the input has committed.
    pub(crate) fn deliver_stored_input(
        &self,
        session_key: &str,
        stored: StoredInput,
    ) -> EnqueueOutcome {
        let StoredInput {
            session_id,
            seq,
            input,
            track_run,
        } = stored;
        if let Some(run) = track_run {
            self.track_scheduled_input(session_id, run, seq);
        }
        let EnqueueInput {
            content,
            send_mode,
            reasoning_effort,
            client_msg_id,
        } = input;
        self.mark_turn_input_delivered(session_id);
        let (content, automated) = shared::PortalMessage::input_wire_parts(content);
        // Registration already replays the durable queue. Adding a second
        // copy to the in-memory offline queue would deliver each input twice.
        let live = self.send_to_connected_session(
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
        );

        EnqueueOutcome {
            seq,
            delivered: true,
            live,
            persisted: true,
            durable: true,
        }
    }
}
