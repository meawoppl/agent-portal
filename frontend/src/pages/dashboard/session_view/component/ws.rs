//! Agent socket events: incoming frames, history replay, render budget and
//! reconnect.

use super::*;

fn append_output(
    buffer: &mut Vec<RenderedMessage>,
    agent: shared::AgentType,
    output: RenderedMessage,
) {
    if agent == shared::AgentType::Antigravity {
        crate::components::renderers::message::push_tool_snapshot(buffer, output);
    } else {
        buffer.push(output);
    }
}

impl SessionView {
    pub(super) fn hydrate_and_connect(
        ctx: &Context<Self>,
        socket_lifetime: &SocketLifetime,
        fallback_cursor: Option<String>,
    ) {
        // Fetch existing messages via REST, then connect WebSocket. History
        // must precede the socket: its newest timestamp becomes the
        // `replay_after` watermark that keeps the server replay to a delta.
        let session_id = ctx.props().session.id;
        let link = ctx.link().clone();
        let portal = ctx.props().portal.clone();
        let lifetime = socket_lifetime.clone();
        socket_lifetime.spawn(async move {
            let mut last_message_time = fallback_cursor;

            // `render_limit` sizes the page server-side to exactly what the
            // local trim keeps (`shared::render_budget`, #1915) — no rows
            // fetched just to be discarded, no underfilled buffer when a turn
            // was dense with free-riding thinking-token markers.
            if let Ok(data) = portal
                .fetch_json::<MessagesResponse>(
                    &format!(
                        "/api/sessions/{}/messages?render_limit={}",
                        session_id, MAX_MESSAGES_PER_SESSION
                    ),
                    On401::Ignore,
                )
                .await
            {
                // An empty page keeps the fallback cursor: subscribing with
                // no watermark would replay the whole retained history.
                last_message_time = data
                    .messages
                    .last()
                    .map(|m| m.created_at.clone())
                    .or(last_message_time);

                link.send_message(SessionViewMsg::LoadHistory(
                    data.messages,
                    last_message_time.clone(),
                ));
            }

            // Connect WebSocket with event callback
            let ws_link = link.clone();
            let on_event = Callback::from(move |event: WsEvent| {
                ws_link.send_message(SessionViewMsg::WsEvent(event));
            });
            connect_websocket(
                &lifetime,
                &portal,
                session_id,
                last_message_time,
                false,
                on_event,
            );
        });
    }

    pub(super) fn handle_ws_event(&mut self, ctx: &Context<Self>, event: WsEvent) -> bool {
        match event {
            WsEvent::ReplayComplete => {
                self.persisted_rows.finish_replay();
                false
            }
            WsEvent::Connected(sender) => {
                self.persisted_rows.begin_replay();
                // Pending requests are replayed after registration. Reset first
                // so a cancellation missed while offline cannot leave a dialog.
                let had_item_previews = !self.item_previews.is_empty();
                self.item_previews.clear();
                self.last_permission_request = None;
                if let Some(dispatcher) = &self.permission_dispatcher {
                    dispatcher.emit(PermissionUpdate::Reset);
                }
                // Same for the live status strip. A tool_result or result that
                // landed while offline arrives through replay (or not at all,
                // when there's nothing new), never through
                // `handle_received_output`, so its pill would never retire. A
                // tool still running re-adds itself on its next heartbeat.
                if self.live_status != LiveStatusSnapshot::default() {
                    self.live_status = LiveStatusSnapshot::default();
                    self.publish_live_status();
                }
                ctx.link()
                    .send_message(SessionViewMsg::WebSocketConnected(sender));
                had_item_previews
            }
            WsEvent::Incompatible(err) => self.handle_ws_error(ctx, err, false),
            WsEvent::Error(err) => {
                ctx.link().send_message(SessionViewMsg::WebSocketError(err));
                false
            }
            WsEvent::Output(message) => {
                // Update the reconnect-replay watermark from the
                // server-assigned `created_at` (closes #784). Falling back to
                // `Date.now()` here — the prior behavior — could miss
                // messages on reconnect when the client/server clocks were
                // skewed: a message persisted at server time T2 < browser
                // `now()` T1 would be filtered out by `replay_history`'s
                // `created_at.gt(T1)` predicate. If the backend didn't send
                // a timestamp (pre-#784 server or an error envelope), keep
                // the prior watermark — a future timestamped message will
                // heal it.
                advance_replay_watermark(&mut self.last_message_timestamp, message.raw_iso());
                ctx.link()
                    .send_message(SessionViewMsg::ReceivedOutput(message.into_live()));
                false
            }
            WsEvent::HistoryBatch(messages, last_created_at, truncated) => {
                if truncated {
                    self.messages.edit().clear();
                    self.persisted_rows.clear();
                    self.last_message_timestamp = None;
                }
                // A reconnect batch is the authoritative state since the last
                // watermark. Discard pre-disconnect Muse ephemera before
                // replaying it; a terminal record may have landed while this
                // browser was offline and therefore never visited the normal
                // live-output cleanup path.
                self.muse_live_turn = MuseLiveTurn::default();
                self.claude_live_turn = ClaudeLiveTurn::default();
                self.item_previews.clear();
                for message in &messages {
                    if let Ok(output) = crate::claude_adapter::parse_output(message.content()) {
                        self.observe_claude_effort(message.content(), &output);
                    }
                }
                let fresh = self.persisted_rows.unseen_replay(messages);
                let buffer = self.messages.edit();
                merge_replay_by_time(buffer, fresh, |message| message.raw_iso());
                if ctx.props().session.agent_type == shared::AgentType::Antigravity {
                    let ordered = std::mem::take(buffer);
                    for output in ordered {
                        append_output(buffer, shared::AgentType::Antigravity, output);
                    }
                }
                deduplicate_secret_notices(buffer);
                self.enforce_render_budget(ctx.props().session.agent_type);
                // Set the reconnect-replay watermark to the server-assigned
                // timestamp of the latest message in the batch (closes
                // #784). Empty batches (or a pre-#784 backend that didn't
                // send `last_created_at`) leave the watermark unchanged.
                advance_replay_watermark(
                    &mut self.last_message_timestamp,
                    last_created_at.as_deref(),
                );
                true
            }
            WsEvent::Permission(perm) => {
                let perm = enrich_codex_file_change_permission(perm, &self.messages);
                self.last_permission_request = Some(perm.clone());
                if let Some(ref dispatcher) = self.permission_dispatcher {
                    dispatcher.emit(PermissionUpdate::Request(perm));
                }
                false
            }
            WsEvent::PermissionCancelled(request_id) => {
                if self
                    .last_permission_request
                    .as_ref()
                    .is_some_and(|p| p.request_id == request_id)
                {
                    self.last_permission_request = None;
                }
                if let Some(dispatcher) = &self.permission_dispatcher {
                    dispatcher.emit(PermissionUpdate::Cancelled(request_id));
                }
                false
            }
            WsEvent::BranchChanged(branch, pr_url, repo_url, open_prs) => {
                ctx.link().send_message(SessionViewMsg::BranchChanged(
                    branch, pr_url, repo_url, open_prs,
                ));
                false
            }
            WsEvent::TurnMetrics(metrics) => {
                ctx.link()
                    .send_message(SessionViewMsg::TurnMetricsReceived(metrics));
                false
            }
            WsEvent::InputProgress {
                client_msg_id,
                stage,
                message,
                queued,
            } => {
                log::debug!("Input {client_msg_id}: {stage:?}");
                // Terminal outcome — the backend has taken responsibility
                // (accepted) or given up (failed); either way stop tracking it
                // for resend so a later reconnect won't re-deliver.
                if matches!(
                    stage,
                    shared::InputDeliveryStage::AgentAccepted | shared::InputDeliveryStage::Failed
                ) {
                    self.outbox.resolve(client_msg_id);
                }
                let updated = update_pending_send_delivery(
                    &mut self.pending_sends,
                    client_msg_id,
                    stage,
                    message.as_deref(),
                    queued,
                );
                if let Some((item_id, active_client_msg_id)) = self.edit_stack_active {
                    if active_client_msg_id == client_msg_id {
                        match stage {
                            shared::InputDeliveryStage::AgentAccepted => {
                                self.mark_edit_stack_item_sent(ctx, item_id, client_msg_id);
                            }
                            shared::InputDeliveryStage::Failed => {
                                self.edit_stack_active = None;
                                self.edit_stack_send_all = false;
                                self.edit_stack_error = Some(message.unwrap_or_else(|| {
                                    "Edit-stack item failed before the agent accepted it"
                                        .to_string()
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                updated
            }
            WsEvent::ContinuationStatus {
                continuation_id,
                status,
            } => {
                ctx.link()
                    .send_message(SessionViewMsg::ContinuationStatus(continuation_id, status));
                false
            }
            WsEvent::ForwardsChanged { open_preview } => {
                // Bump the counter the chip strip watches; it refetches the
                // forward list (docs/PORT_FORWARDING.md).
                self.open_forward_on_load |= open_preview;
                self.forwards_refresh = self.forwards_refresh.wrapping_add(1);
                true
            }
            WsEvent::EditStackUpdated { items } => {
                self.apply_edit_stack_snapshot(items);
                true
            }
            WsEvent::UploadResult(fields) => self.handle_upload_result(fields),
            WsEvent::ToolProgress {
                tool_use_id,
                parent_tool_use_id,
                tool_name,
                elapsed_time_seconds,
                subagent_type,
                subagent_retry,
            } => {
                // Ephemeral live status: refresh the running-tool strip. Never
                // touches `messages` (no persistence, no replay watermark).
                let key = running_tool_key(&tool_use_id, parent_tool_use_id.as_deref());
                self.live_status
                    .permission_checks
                    .retain(|check| check.tool_use_id != key);
                upsert_tool_progress(
                    &mut self.live_status.active_tools,
                    ActiveToolProgress {
                        key,
                        tool_name,
                        elapsed_seconds: elapsed_time_seconds,
                        subagent_type,
                        subagent_retry,
                    },
                );
                self.publish_live_status();
                false
            }
            WsEvent::AgentProgress(bars) => {
                if self.agent_progress == bars {
                    return false;
                }
                self.agent_progress = bars;
                true
            }
            WsEvent::Ephemeral(payload) => {
                if let Some(preview) = shared::live_preview::LivePreview::from_payload(&payload) {
                    if preview.key.kind == shared::live_preview::LivePreviewKind::MuseReply {
                        if ctx.props().session.agent_type != shared::AgentType::Muse {
                            return false;
                        }
                        self.muse_live_turn.set_reply(preview);
                        return true;
                    }
                    return self
                        .item_previews
                        .push(ctx.props().session.agent_type, preview);
                }
                if let Ok(crate::claude_adapter::ClaudeOutput::System(system)) =
                    serde_json::from_value(payload.clone())
                {
                    if let Some(status) = system.as_permission_check_status() {
                        super::super::helpers::update_permission_checks(
                            &mut self.live_status.permission_checks,
                            &status,
                        );
                        self.publish_live_status();
                        return false;
                    }
                }
                if payload.get("type").and_then(|value| value.as_str()) == Some("prompt_suggestion")
                {
                    if let Ok(crate::claude_adapter::ClaudeOutput::PromptSuggestion(suggestion)) =
                        serde_json::from_value(payload.clone())
                    {
                        if let Some(dispatcher) = &self.input_bar_dispatcher {
                            dispatcher
                                .emit(InputBarInbound::PromptSuggestion(suggestion.suggestion));
                        }
                    }
                    return false;
                }
                if ctx.props().session.agent_type == shared::AgentType::Muse
                    && payload.get("type").and_then(|value| value.as_str()) == Some("muse_record")
                {
                    self.muse_live_turn.push(payload);
                    return true;
                }
                if ctx.props().session.agent_type == shared::AgentType::Claude
                    && payload.get("type").and_then(|value| value.as_str()) == Some("stream_event")
                {
                    return self.claude_live_turn.push(payload);
                }
                // Non-Muse transient status: replace the strip line. Never touches
                // `messages` (no persistence, no replay watermark). A frame we
                // can't summarize is ignored rather than clearing a good line.
                // Muse was routed into its task-tree overlay above.
                if let Some(summary) = ephemeral_summary(&payload) {
                    self.live_status.ephemeral_status = Some(summary);
                    self.publish_live_status();
                }
                false
            }
        }
    }

    /// Hydrate the message buffer + task panel from a REST history batch.
    /// Each message is classified once via [`classify_output_msg_type`],
    /// task events are forwarded to the panel via [`derive_task_events`],
    /// and portal metadata stays in the typed sidecar carried by the API.
    pub(super) fn handle_load_history(
        &mut self,
        ctx: &Context<Self>,
        messages: Vec<MessageData>,
        last_timestamp: Option<String>,
    ) {
        let session_key = Self::session_key(ctx);
        self.dispatch_tasks(TasksInbound::ClearForReplay);
        self.claude_effort = Default::default();
        for msg in &messages {
            let tag = classify_output_msg_type(&msg.content);
            if let Ok(claude_msg) = crate::claude_adapter::parse_output(&msg.content) {
                self.observe_claude_effort(&msg.content, &claude_msg);
                for ev in derive_task_events(&claude_msg, &msg.created_at, false) {
                    self.dispatch_tasks(TasksInbound::Replay(ev));
                }
            }
            let ts_ms = parse_iso_ms_utc(&msg.created_at);
            if ts_ms.is_finite() && !tag.is_suppressed() {
                ctx.props().on_activity.emit((session_key, tag, ts_ms));
            }
        }
        let buffer = self.messages.edit();
        self.persisted_rows.clear();
        buffer.clear();
        let fresh = self.persisted_rows.unseen_replay(
            messages
                .into_iter()
                .map(|m| RenderedMessage::new(m.content, m.meta))
                .collect(),
        );
        for output in fresh {
            append_output(buffer, ctx.props().session.agent_type, output);
        }
        retain_newest_items_by_cost(buffer, MAX_MESSAGES_PER_SESSION, |message| {
            message.counts_toward_render_limit(ctx.props().session.agent_type)
        });
        self.persisted_rows.finish_replay();
        deduplicate_secret_notices(buffer);
        self.last_message_timestamp = last_timestamp;
    }

    pub(super) fn observe_claude_effort(
        &mut self,
        content: &str,
        output: &crate::claude_adapter::ClaudeOutput,
    ) {
        if matches!(output, crate::claude_adapter::ClaudeOutput::System(_)) {
            let capability =
                serde_json::from_str::<shared::claude_effort::ClaudeEffortCapability>(content)
                    .unwrap_or_default();
            self.claude_effort.observe(output, capability);
        }
    }

    pub(super) fn handle_received_output(
        &mut self,
        ctx: &Context<Self>,
        output: RenderedMessage,
    ) -> bool {
        if self.persisted_rows.seen_live(&output) {
            return false;
        }
        if output.secret_request_id().is_some_and(|id| {
            self.messages
                .iter()
                .any(|message| message.secret_request_id() == Some(id))
        }) {
            return false;
        }
        let tag = classify_output_msg_type(output.content());
        if let Some(shared::MessageSource::Agent { session_id, .. }) = output.source() {
            ctx.props().on_agent_message.emit((
                ctx.props().portal.session_key(*session_id),
                Self::session_key(ctx),
                js_sys::Date::now(),
            ));
        }
        if let Ok(claude_msg) = crate::claude_adapter::parse_output(output.content()) {
            self.observe_claude_effort(output.content(), &claude_msg);
            // Live task events use the server-assigned row timestamp when the
            // backend supplied it, falling back to browser time only for
            // pre-metadata/error frames.
            for ev in derive_task_events(&claude_msg, output.raw_iso().unwrap_or_default(), true) {
                self.dispatch_tasks(TasksInbound::Live(ev));
            }
        }
        let activity_ts = output
            .raw_iso()
            .map(parse_iso_ms_utc)
            .filter(|ts| ts.is_finite())
            .unwrap_or_else(js_sys::Date::now);
        if !tag.is_suppressed() {
            ctx.props()
                .on_activity
                .emit((Self::session_key(ctx), tag, activity_ts));
        }
        reconcile_pending_sends(&mut self.pending_sends, tag, output.content());
        if let Some((item_id, status)) = reconcile_edit_stack_activity(
            &mut self.edit_stack_active,
            &mut self.edit_stack_send_all,
            tag,
        ) {
            self.complete_edit_stack_item(ctx, item_id, status);
        }

        // Retire any active-tool strip entries this message completes: a
        // tool_result for the running tool, or a turn `result` that ends the
        // turn entirely. (The live heartbeat side-channel only adds entries.)
        let tools_changed =
            clear_completed_tools(&mut self.live_status.active_tools, output.content());
        let check_count = self.live_status.permission_checks.len();
        super::super::helpers::clear_permission_checks(
            &mut self.live_status.permission_checks,
            output.content(),
        );
        // Generic status is superseded by any durable message. Muse live
        // records instead stay overlaid on their matching group until the
        // durable terminal record makes the whole turn replayable.
        let had_status = self.live_status.ephemeral_status.take().is_some();
        if had_status || tools_changed || check_count != self.live_status.permission_checks.len() {
            self.publish_live_status();
        }
        self.muse_live_turn.clear_if_terminal(output.content());
        self.claude_live_turn.observe_durable(output.content());
        self.item_previews
            .observe_durable(ctx.props().session.agent_type, output.content());

        append_output(self.messages.edit(), ctx.props().session.agent_type, output);
        self.enforce_render_budget(ctx.props().session.agent_type);
        self.drain_edit_stack_queue_if_idle(ctx);
        true
    }

    /// Trim the live buffer to the budget for the current scroll state (see
    /// [`live_render_budget`]). Called again when tailing resumes, so the
    /// backlog deferred while scrolled back is dropped while the view is
    /// pinned to the bottom, where the eviction can't be seen.
    pub(super) fn enforce_render_budget(&mut self, agent_type: shared::AgentType) {
        let budget = live_render_budget(self.should_autoscroll);
        let counts = |message: &RenderedMessage| message.counts_toward_render_limit(agent_type);
        // Only take the mutable path (which invalidates the cached grouping)
        // when something will actually be trimmed.
        if self.messages.iter().filter(|m| counts(m)).count() > budget {
            retain_newest_items_by_cost(self.messages.edit(), budget, counts);
        }
    }

    pub(super) fn publish_live_status(&self) {
        if let Some(dispatcher) = &self.live_status_dispatcher {
            dispatcher.emit(self.live_status.clone());
        }
    }

    pub(super) fn handle_ws_error(
        &mut self,
        ctx: &Context<Self>,
        err: String,
        retryable: bool,
    ) -> bool {
        self.ws_connected = false;
        self.ws_sender = None;
        ctx.props()
            .on_connected_change
            .emit((Self::session_key(ctx), false));

        const MAX_ATTEMPTS: u32 = 10;
        self.reconnect_timer = None;
        if retryable && self.reconnect_attempt < MAX_ATTEMPTS {
            self.reconnect_attempt += 1;
            let delay_ms = calculate_backoff(self.reconnect_attempt - 1, js_sys::Math::random());
            log::info!(
                "WebSocket disconnected, reconnecting in {}ms (attempt {})",
                delay_ms,
                self.reconnect_attempt
            );

            let link = ctx.link().clone();
            self.reconnect_timer = Some(Timeout::new(delay_ms, move || {
                link.send_message(SessionViewMsg::AttemptReconnect);
            }));
        } else {
            self.messages.edit().push(RenderedMessage::local(
                shared::LocalFrame::error(format!("Connection lost: {}", err)),
                None,
            ));
        }
        true
    }

    pub(super) fn attempt_reconnect(&self, ctx: &Context<Self>) {
        let link = ctx.link().clone();
        let session_id = ctx.props().session.id;
        let replay_after = self.last_message_timestamp.clone();

        let on_event = Callback::from(move |event: WsEvent| {
            link.send_message(SessionViewMsg::WsEvent(event));
        });
        connect_websocket(
            &self.socket_lifetime,
            &ctx.props().portal,
            session_id,
            replay_after,
            true,
            on_event,
        );
    }
}
