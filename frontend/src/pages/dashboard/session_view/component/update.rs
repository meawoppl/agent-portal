//! Message handling for [`SessionView`].

use super::*;

impl SessionView {
    pub(super) fn reduce(&mut self, ctx: &Context<Self>, msg: SessionViewMsg) -> bool {
        let writable = ctx.props().portal.can_write() && ctx.props().session.my_role.can_mutate();
        if !writable
            && matches!(
                &msg,
                SessionViewMsg::PermissionAnswered(..)
                    | SessionViewMsg::SendText(..)
                    | SessionViewMsg::SendFrame(..)
                    | SessionViewMsg::UploadPrompt { .. }
                    | SessionViewMsg::SecretDrop { .. }
                    | SessionViewMsg::Interrupt
                    | SessionViewMsg::SendNextEditStackItem
                    | SessionViewMsg::SendEditStackItem(..)
                    | SessionViewMsg::SendAllEditStack
                    | SessionViewMsg::DismissEditStackItem(..)
                    | SessionViewMsg::ScheduleLimitContinuation(..)
                    | SessionViewMsg::ShowForkDialog
            )
        {
            return false;
        }
        if ctx.props().portal.is_linked()
            && matches!(
                &msg,
                SessionViewMsg::OpenForwardSurface(..)
                    | SessionViewMsg::ShowClaudeLogin
                    | SessionViewMsg::TogglePluginsPanel
            )
        {
            return false;
        }
        match msg {
            SessionViewMsg::WsEvent(event) => self.handle_ws_event(ctx, event),
            SessionViewMsg::ShowForkDialog => {
                self.show_fork_dialog = true;
                true
            }
            SessionViewMsg::HideForkDialog => {
                self.show_fork_dialog = false;
                true
            }
            SessionViewMsg::ShowClaudeLogin => {
                self.show_claude_login = true;
                true
            }
            SessionViewMsg::ClaudeSignedIn => {
                // Only a note: nothing is restarted or resent for the user.
                let link = ctx.link().clone();
                let dismiss = Timeout::new(15_000, move || {
                    link.send_message(SessionViewMsg::DismissClaudeSignInNotice);
                });
                self.claude_signin_notice = Some((ctx.props().launch_count, dismiss));
                ctx.props().on_agent_auth_changed.emit(());
                true
            }
            SessionViewMsg::DismissClaudeSignInNotice => {
                self.claude_signin_notice = None;
                true
            }
            SessionViewMsg::HideClaudeLogin => {
                self.show_claude_login = false;
                true
            }
            SessionViewMsg::LoadHistory(messages, last_timestamp) => {
                self.handle_load_history(ctx, messages, last_timestamp);
                true
            }
            SessionViewMsg::ReceivedOutput(output) => self.handle_received_output(ctx, output),
            SessionViewMsg::PermissionDispatcherRegistered(dispatcher) => {
                self.permission_dispatcher = Some(dispatcher);
                false
            }
            SessionViewMsg::PermissionPendingChanged(pending) => {
                self.has_pending_permission = pending;
                false
            }
            SessionViewMsg::PermissionAnswered(request_id, kind) => {
                let Some(perm) = self.last_permission_request.take() else {
                    return false;
                };
                if let Some(ref sender) = self.ws_sender {
                    if perm.request_id != request_id || perm.requires_fresh_human_decision() {
                        return false;
                    }
                    let frame = build_permission_response(request_id, kind, &perm);
                    send_message(sender, ClientToServer::PermissionResponse(frame));
                }
                // Textarea refocus is handled separately via
                // `PermissionHandlerProps::on_refocus_input`, which the
                // parent routes through the `InputBar` dispatcher.
                false
            }
            SessionViewMsg::WebSocketConnected(sender) => {
                // Cold-load telemetry (#1915): first live connection of the
                // focused session, measured from navigation start.
                if !self.ws_connected && self.reconnect_attempt == 0 && ctx.props().focused {
                    if let Some(now) = web_sys::window()
                        .and_then(|w| w.performance())
                        .map(|p| p.now())
                    {
                        log::info!(
                            "cold-load: focused session {} live in {:.0}ms",
                            ctx.props().session.id,
                            now
                        );
                    }
                }
                self.ws_connected = true;
                self.ws_sender = Some(sender);
                self.reconnect_attempt = 0;
                self.reconnect_timer = None;
                // Home replay uses backend message-id deduplication. Linked
                // authority never automatically replays unresolved mutations.
                if ctx.props().portal.is_linked() {
                    // Never replay uncertain remote mutations on reconnect.
                    // Preserve their visible delivery warning for user review.
                    for (id, transmitted) in self.outbox.delivery_states() {
                        self.outbox.resolve(id);
                        update_pending_send_delivery(
                            &mut self.pending_sends,
                            id,
                            shared::InputDeliveryStage::Failed,
                            Some(if transmitted {
                                "Delivery uncertain after reconnect; check the transcript before retrying"
                            } else {
                                "Not sent; retry when connected"
                            }),
                            false,
                        );
                    }
                } else {
                    self.flush_outbox();
                }
                self.drain_edit_stack_queue_if_idle(ctx);
                ctx.props()
                    .on_connected_change
                    .emit((Self::session_key(ctx), true));
                true
            }
            SessionViewMsg::WebSocketError(err) => self.handle_ws_error(ctx, err, true),
            SessionViewMsg::AttemptReconnect => {
                self.attempt_reconnect(ctx);
                false
            }
            SessionViewMsg::BranchChanged(branch, pr_url, repo_url, open_prs) => {
                ctx.props().on_branch_change.emit((
                    Self::session_key(ctx),
                    branch,
                    pr_url,
                    repo_url,
                    open_prs,
                ));
                false
            }
            SessionViewMsg::LiveStatusRegistered(dispatcher) => {
                self.live_status_dispatcher = Some(dispatcher);
                self.publish_live_status();
                false
            }
            SessionViewMsg::LiveStatusRendered => {
                // The strip can change the tail height without rendering this view.
                if let Some(element) = self.messages_ref.cast::<Element>() {
                    self.follow_transcript_tail(&element);
                }
                false
            }
            SessionViewMsg::TasksDispatcherRegistered(dispatcher) => {
                self.tasks_dispatcher = Some(dispatcher);
                false
            }
            SessionViewMsg::InputBarDispatcherRegistered(dispatcher) => {
                self.input_bar_dispatcher = Some(dispatcher);
                false
            }
            SessionViewMsg::SendText(input, mode, reasoning_effort) => {
                self.send_text_input(input, mode, reasoning_effort);
                true
            }
            SessionViewMsg::SendFrame(frame) => match frame {
                // User input goes through the outbox so it survives a
                // reconnect; other frames (interrupts, permission responses)
                // are transient and fire-and-forget.
                ClientToServer::AgentInput {
                    content,
                    send_mode,
                    reasoning_effort,
                    ..
                } => {
                    self.dispatch_agent_input(content, send_mode, reasoning_effort);
                    true
                }
                other => {
                    match &self.ws_sender {
                        Some(sender) => {
                            send_message(sender, other);
                        }
                        // Upload frames are not queued like agent input. A new
                        // session's composer is usable before its socket
                        // connects, so without this the frames were dropped and
                        // the held prompt later announced a file that never
                        // arrived. Record a failure so the prompt is refused.
                        None => {
                            if let ClientToServer::FileUploadStart(fields) = other {
                                self.early_upload_results.insert(
                                    fields.upload_id.clone(),
                                    shared::FileUploadResultFields {
                                        upload_id: fields.upload_id,
                                        success: false,
                                        error: Some(
                                            "the session is not connected yet; try again once it connects"
                                                .to_string(),
                                        ),
                                        path: None,
                                    },
                                );
                            }
                        }
                    }
                    false
                }
            },
            SessionViewMsg::UploadError(err) => {
                self.push_upload_error(&err);
                true
            }
            SessionViewMsg::UploadPrompt(prompt) => self.handle_upload_prompt(ctx, prompt),
            SessionViewMsg::SecretDrop {
                upload_id,
                file_size,
                reasoning_effort,
            } => self.handle_secret_drop(ctx, upload_id, file_size, reasoning_effort),
            SessionViewMsg::OpenForwardSurface(forward) => {
                if let Some(surface) = self.active_surface.as_mut() {
                    let same_forward = surface
                        .forward()
                        .is_some_and(|current| current.port == forward.port);
                    if same_forward {
                        surface.update_forward(forward);
                        surface.collapsed = !surface.collapsed;
                        save_open_surface(surface, &ctx.props().portal);
                        return true;
                    }
                }
                let mode = if is_mobile_surface_viewport() {
                    SessionSurfaceMode::Fullscreen
                } else {
                    SessionSurfaceMode::Split
                };
                let surface = SessionSurface::from_forward(ctx.props().session.id, forward, mode);
                save_open_surface(&surface, &ctx.props().portal);
                self.edit_stack_panel_open = false;
                self.active_surface = Some(surface);
                true
            }
            SessionViewMsg::EditStackLoaded(items) => {
                self.apply_edit_stack_snapshot(items);
                self.drain_edit_stack_queue_if_idle(ctx);
                true
            }
            SessionViewMsg::EditStackRequestFailed(err) => {
                self.edit_stack_error = Some(err);
                true
            }
            SessionViewMsg::PluginInventoryLoaded((session_id, data)) => {
                if session_id != ctx.props().session.id {
                    return false;
                }
                self.plugins = data.plugins;
                self.injected_context = data.injected_context;
                self.plugin_context_pending = data.context_pending;
                self.plugin_error = None;
                true
            }
            SessionViewMsg::TogglePluginsPanel => {
                let plugins_open = self
                    .active_surface
                    .as_ref()
                    .is_some_and(SessionSurface::is_plugins);
                if plugins_open {
                    self.active_surface = None;
                    self.resize_listeners.clear();
                } else {
                    let mode = if is_mobile_surface_viewport() {
                        SessionSurfaceMode::Fullscreen
                    } else {
                        SessionSurfaceMode::Split
                    };
                    self.active_surface =
                        Some(SessionSurface::from_plugins(ctx.props().session.id, mode));
                    self.edit_stack_panel_open = false;
                }
                true
            }
            SessionViewMsg::HidePluginsPanel => {
                if self
                    .active_surface
                    .as_ref()
                    .is_some_and(SessionSurface::is_plugins)
                {
                    self.active_surface = None;
                    self.resize_listeners.clear();
                    return true;
                }
                false
            }
            SessionViewMsg::TogglePluginNotice => {
                self.plugin_notice_expanded = !self.plugin_notice_expanded;
                save_plugin_notice_expanded(
                    ctx.props().session.id,
                    self.plugin_notice_expanded,
                    &ctx.props().portal,
                );
                true
            }
            SessionViewMsg::ToggleEditStackPanel => {
                let queue_open = self
                    .active_surface
                    .as_ref()
                    .is_some_and(SessionSurface::is_work_queue);
                if queue_open {
                    self.active_surface = None;
                    self.edit_stack_panel_open = false;
                    self.resize_listeners.clear();
                } else {
                    let mode = if is_mobile_surface_viewport() {
                        SessionSurfaceMode::Fullscreen
                    } else {
                        SessionSurfaceMode::Split
                    };
                    self.active_surface = Some(SessionSurface::from_work_queue(
                        ctx.props().session.id,
                        mode,
                    ));
                    self.edit_stack_panel_open = true;
                    edit_stack_fetch(ctx);
                }
                true
            }
            SessionViewMsg::HideEditStackPanel => {
                self.edit_stack_panel_open = false;
                if self
                    .active_surface
                    .as_ref()
                    .is_some_and(SessionSurface::is_work_queue)
                {
                    self.active_surface = None;
                    self.resize_listeners.clear();
                }
                true
            }
            SessionViewMsg::ShowPendingEditStack => {
                self.edit_stack_view = EditStackView::Pending;
                true
            }
            SessionViewMsg::ShowPastEditStack => {
                self.edit_stack_view = EditStackView::Past;
                true
            }
            SessionViewMsg::SendNextEditStackItem => {
                if let Some(item_id) = self
                    .edit_stack_items
                    .iter()
                    .find(|item| item.status == "pending")
                    .map(|item| item.id)
                {
                    self.edit_stack_send_all = false;
                    self.send_edit_stack_item(item_id)
                } else {
                    false
                }
            }
            SessionViewMsg::SendEditStackItem(item_id) => self.send_edit_stack_item(item_id),
            SessionViewMsg::SendAllEditStack => {
                self.edit_stack_send_all = true;
                self.drain_edit_stack_queue_if_idle(ctx);
                true
            }
            SessionViewMsg::DismissEditStackItem(item_id) => {
                self.dismiss_edit_stack_item(ctx, item_id);
                true
            }
            SessionViewMsg::ForwardsLoaded(forwards) => {
                if self.open_forward_on_load {
                    self.open_forward_on_load = false;
                    if let Some(forward) = forwards.first() {
                        let mode = if is_mobile_surface_viewport() {
                            SessionSurfaceMode::Fullscreen
                        } else {
                            SessionSurfaceMode::Split
                        };
                        let surface = SessionSurface::from_forward(
                            ctx.props().session.id,
                            forward.clone(),
                            mode,
                        );
                        save_open_surface(&surface, &ctx.props().portal);
                        self.edit_stack_panel_open = false;
                        self.pending_surface_restore = None;
                        self.active_surface = Some(surface);
                        return true;
                    }
                }
                if self.active_surface.is_none() {
                    if let Some(memory) = self.pending_surface_restore.take() {
                        if let Some(surface) = memory.restore(ctx.props().session.id, &forwards) {
                            self.edit_stack_panel_open = false;
                            self.active_surface = Some(surface);
                            return true;
                        }
                        clear_open_surface(ctx.props().session.id, &ctx.props().portal);
                    }
                }
                let Some(surface) = self.active_surface.as_mut() else {
                    return false;
                };
                let Some(current) = surface.forward() else {
                    return false;
                };
                if let Some(next) = forwards.iter().find(|forward| forward.port == current.port) {
                    if next != current {
                        surface.update_forward(next.clone());
                        return true;
                    }
                    return false;
                }
                self.active_surface = None;
                clear_open_surface(ctx.props().session.id, &ctx.props().portal);
                true
            }
            SessionViewMsg::CloseSurface => {
                let was_transient = self
                    .active_surface
                    .as_ref()
                    .is_some_and(|surface| surface.is_work_queue() || surface.is_plugins());
                self.active_surface = None;
                self.pending_surface_restore = None;
                if was_transient {
                    self.edit_stack_panel_open = false;
                } else {
                    clear_open_surface(ctx.props().session.id, &ctx.props().portal);
                }
                self.resize_listeners.clear();
                true
            }
            SessionViewMsg::ToggleSurfaceCollapsed => {
                let Some(surface) = self.active_surface.as_mut() else {
                    return false;
                };
                surface.collapsed = !surface.collapsed;
                save_open_surface(surface, &ctx.props().portal);
                true
            }
            SessionViewMsg::ToggleSurfaceMode => {
                let Some(surface) = self.active_surface.as_mut() else {
                    return false;
                };
                surface.mode = match surface.mode {
                    SessionSurfaceMode::Split => SessionSurfaceMode::Fullscreen,
                    SessionSurfaceMode::Fullscreen => SessionSurfaceMode::Split,
                };
                save_open_surface(surface, &ctx.props().portal);
                true
            }
            SessionViewMsg::SurfaceResizeStart(event) => {
                event.prevent_default();
                if event.button() != 0 {
                    return false;
                }
                if self.active_surface.is_none() {
                    return false;
                }
                let Some(element) = self.body_ref.cast::<Element>() else {
                    return false;
                };
                // Capture the pointer on the handle. The surface next to it is
                // an iframe, and without capture the parent document stops
                // receiving move/up events the moment the cursor crosses into
                // it, which ends the drag after a pixel or two.
                let Some(handle) = event.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                    return false;
                };
                if handle.set_pointer_capture(event.pointer_id()).is_err() {
                    return false;
                }
                let rect = element.get_bounding_client_rect();
                let vertical = rect.width() < 900.0;
                let link = ctx.link().clone();
                let move_listener = EventListener::new(&handle, "pointermove", move |event| {
                    let Some(event) = event.dyn_ref::<PointerEvent>() else {
                        return;
                    };
                    let raw_percent = if vertical {
                        ((rect.bottom() - f64::from(event.client_y())) / rect.height()) * 100.0
                    } else {
                        ((rect.right() - f64::from(event.client_x())) / rect.width()) * 100.0
                    };
                    link.send_message(SessionViewMsg::SurfaceResizeTo(raw_percent));
                });
                // `lostpointercapture` fires after pointerup/pointercancel and
                // whenever the browser revokes capture, so it is the one
                // reliable end-of-drag signal.
                let link = ctx.link().clone();
                let end_listener = EventListener::new(&handle, "lostpointercapture", move |_| {
                    link.send_message(SessionViewMsg::SurfaceResizeEnd);
                });
                self.resize_listeners = vec![move_listener, end_listener];
                true
            }
            SessionViewMsg::SurfaceResizeTo(percent) => {
                self.surface_split_percent = clamp_split_percent(percent);
                true
            }
            SessionViewMsg::SurfaceResizeEnd => {
                self.resize_listeners.clear();
                save_split_percent(
                    ctx.props().session.id,
                    self.surface_split_percent,
                    &ctx.props().portal,
                );
                true
            }
            SessionViewMsg::EscapeSurface => {
                let Some(surface) = self.active_surface.as_mut() else {
                    return false;
                };
                if surface.mode == SessionSurfaceMode::Fullscreen {
                    surface.mode = SessionSurfaceMode::Split;
                    save_open_surface(surface, &ctx.props().portal);
                } else {
                    let was_transient = surface.is_work_queue() || surface.is_plugins();
                    self.active_surface = None;
                    if was_transient {
                        self.edit_stack_panel_open = false;
                    } else {
                        clear_open_surface(ctx.props().session.id, &ctx.props().portal);
                    }
                }
                true
            }
            SessionViewMsg::UploadCommitTimeout => {
                if self.pending_secret_drop.take().is_some() {
                    self.push_upload_error("secret upload commit timed out");
                    return true;
                }
                if let Some(pending) = self.pending_upload_prompt.take() {
                    // Never tell the agent about a file the host has not
                    // confirmed writing: that is how a lost upload turned
                    // into a prompt pointing at a missing file.
                    log::warn!(
                        "Upload commit ack timed out ({} outstanding); prompt not sent",
                        pending.remaining.len()
                    );
                    self.push_upload_error("the agent host did not confirm the upload in time");
                    true
                } else {
                    false
                }
            }
            SessionViewMsg::Interrupt => {
                if let Some(ref sender) = self.ws_sender {
                    log::info!("Sending interrupt to session");
                    send_message(sender, ClientToServer::Interrupt);
                }
                false
            }
            SessionViewMsg::AutoscrollChanged(at_bottom) => {
                // Scroll events fire continuously; only re-render on a real
                // transition so long message lists stay performant.
                match autoscroll_transition(self.should_autoscroll, at_bottom) {
                    Some(next) => {
                        self.should_autoscroll = next;
                        self.enforce_render_budget(ctx.props().session.agent_type);
                        true
                    }
                    None => false,
                }
            }
            SessionViewMsg::RefocusInput => {
                if let Some(dispatcher) = &self.input_bar_dispatcher {
                    dispatcher.emit(InputBarInbound::FocusTextarea);
                }
                false
            }
            SessionViewMsg::TranscriptResized => {
                if let Some(element) = self.messages_ref.cast::<Element>() {
                    self.observe_newest_messages(&element);
                    self.follow_transcript_tail(&element);
                }
                false
            }
            SessionViewMsg::JumpToLive => {
                self.should_autoscroll = true;
                self.enforce_render_budget(ctx.props().session.agent_type);
                // rendered() will see the flag and snap to bottom on the
                // next paint.
                true
            }
            SessionViewMsg::LoadTurnMetrics(mut metrics) => {
                // REST hydration arrives once per session load. Sort by
                // started_at ASC defensively even though the backend
                // already orders that way — the join walk depends on
                // strict order.
                sort_turn_metrics_by_start(&mut metrics);
                self.turn_metrics = metrics;
                true
            }
            SessionViewMsg::TurnMetricsReceived(metrics) => {
                insert_turn_metrics_sorted(&mut self.turn_metrics, *metrics);
                true
            }
            SessionViewMsg::ScheduleLimitContinuation(continuation_id) => {
                Rc::make_mut(&mut self.continuation_statuses)
                    .insert(continuation_id, "scheduling".to_string());
                if let Some(ref sender) = self.ws_sender {
                    send_message(
                        sender,
                        ClientToServer::ScheduleLimitContinuation { continuation_id },
                    );
                }
                true
            }
            SessionViewMsg::ContinuationStatus(continuation_id, status) => {
                Rc::make_mut(&mut self.continuation_statuses).insert(continuation_id, status);
                true
            }
        }
    }
}
