//! Rendering: the main view, its child components and message grouping.

use super::*;

pub(super) fn render_claude_signin_notice(
    hostname: &str,
    on_dismiss: Callback<MouseEvent>,
) -> Html {
    html! {
        <div class="session-signin-notice" role="status">
            <span class="session-failure-text">
                { format!("Signed in to Claude on {hostname}. The running agent may need restarting to pick up the new sign-in: pause and resume this session from its menu.") }
            </span>
            <button type="button" class="session-failure-dismiss" aria-label="Dismiss" onclick={on_dismiss}>
                { "×" }
            </button>
        </div>
    }
}

/// The banner for a session whose agent failed to start or exited badly.
/// Its text, including any launcher error, is a plain text node, never
/// rendered as markdown or HTML.
pub(super) fn render_session_failure(props: &SessionViewProps, session: SessionKey) -> Html {
    let Some(failure) = &props.failure else {
        return html! {};
    };
    let dismiss = props
        .on_dismiss_failure
        .reform(move |_: MouseEvent| session);
    html! {
        <div class="session-failure" role="alert">
            <span class="session-failure-text">{ failure.message() }</span>
            <button type="button" class="session-failure-dismiss" aria-label="Dismiss" onclick={dismiss}>
                { "×" }
            </button>
        </div>
    }
}

impl SessionView {
    pub(super) fn render(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();
        let is_tailing = self.should_autoscroll;
        let on_jump_to_live = link.callback(|e: MouseEvent| {
            e.stop_propagation();
            SessionViewMsg::JumpToLive
        });
        let on_schedule_continuation = &self.on_schedule_continuation;

        let presentation = self.group_presentation(ctx);
        let groups = &presentation.groups;
        let on_claude_login = self.claude_login_callback(ctx);
        let live_muse_group = self.muse_live_turn.causation_id.as_deref().and_then(|id| {
            groups
                .iter()
                .rposition(|group| group.muse_causation_id().as_deref() == Some(id))
        });
        let session_id = ctx.props().session.id;
        let masked = self.claude_live_turn.masked;
        let live_reply_group =
            super::super::helpers::live_reply_group(groups, !self.pending_sends.is_empty())
                .filter(|_| self.claude_live_turn.live_messages().next().is_some());
        let claude_live_parts = live_reply_group.map(|_| {
            Rc::new(
                self.claude_live_turn
                    .live_messages()
                    .flat_map(|live| {
                        crate::components::renderers::message::render_live_assistant_parts(
                            live, masked, session_id,
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        });
        let claude_live_label = live_reply_group.and_then(|_| {
            self.claude_live_turn
                .live_messages()
                .find_map(crate::components::renderers::message::live_assistant_label)
        });
        let unmatched_muse_tree = if ctx.props().session.agent_type == shared::AgentType::Muse
            && !self.muse_live_turn.events.is_empty()
            && live_muse_group.is_none()
        {
            let mut tree = crate::components::renderers::muse::TaskTree::default();
            for event in self.muse_live_turn.events.iter() {
                tree.apply(event);
            }
            Some(tree)
        } else {
            None
        };
        let launcher_version = ctx
            .props()
            .session
            .launcher_version
            .as_deref()
            .filter(|version| shared::strings::is_non_empty(version));
        let status_class = if ctx.props().session.status.as_str() == "active" {
            "status connected"
        } else {
            "status disconnected"
        };
        // Only the session owner may revoke a forward; the chip strip hides
        // the revoke button for other members (the backend enforces this too).
        let is_forward_owner = ctx
            .props()
            .current_user_id
            .as_deref()
            .is_some_and(|uid| uid == ctx.props().session.user_id.to_string());
        let pending_work_count = self
            .edit_stack_items
            .iter()
            .filter(|item| item.status == "pending")
            .count();
        let queue_open = self
            .active_surface
            .as_ref()
            .is_some_and(SessionSurface::is_work_queue);
        let work_queue_needs_attention = pending_work_count > 0 || self.edit_stack_error.is_some();
        let work_queue_active = queue_open || work_queue_needs_attention;

        html! {
            <ContextProvider<PortalClient> context={ctx.props().portal.clone()}>
            <div class={classes!("session-view", ctx.props().focused.then_some("focused"))}>
                if ctx.props().portal.is_linked() {
                    <div class="linked-session-origin">
                        <span class="linked-account-label">{format!("{} · {}", ctx.props().portal.origin(), ctx.props().portal.account_label().unwrap_or("Linked account"))}</span>
                        <a href={ctx.props().portal.url(&format!("/dashboard?session={}", ctx.props().session.id))} target="_blank" rel="noopener noreferrer">{"Open on portal"}</a>
                    </div>
                }
                <div class="session-view-header">
                    <crate::components::SessionName key={Self::session_key(ctx).to_string()} session={ctx.props().session.clone()} on_renamed={ctx.props().on_renamed.clone()} />
                    // Which model this session is running — claude's transcript
                    // badges carry it per-message, but codex and muse wire
                    // events don't, so the header is the one place it reads
                    // uniformly. `last_model` comes from turn metrics (all
                    // three agents emit them) with the live-turn overlay from
                    // the page, so it tracks mid-session model switches.
                    if ctx.props().portal.is_linked() {
                        if let Some(model) = ctx.props().session.last_model.as_deref() {
                            <span class="session-model" title="Model this session last reported">
                                { model }
                            </span>
                        }
                    } else {
                        <crate::components::SessionModelPicker
                            key={ctx.props().session.id.to_string()}
                            session_id={ctx.props().session.id}
                            agent_type={ctx.props().session.agent_type}
                            current={ctx.props().session.last_model.clone()}
                        />
                    }
                    <span class="session-hostname">{ &ctx.props().session.hostname }</span>
                    <span class="session-path">{ &ctx.props().session.working_directory }</span>
                    if let Some(version) = launcher_version {
                        <span
                            class="session-launcher-version"
                            title="Launcher version"
                        >
                            { format!("launcher v{}", version) }
                        </span>
                    }
                    if !ctx.props().portal.is_linked() {
                        <PluginSelector
                            key={ctx.props().session.id.to_string()}
                            session_id={ctx.props().session.id}
                            is_owner={is_forward_owner}
                            on_loaded={self.child_callbacks.plugin_inventory_loaded.clone()}
                            on_details={self.child_callbacks.toggle_plugins_panel.clone()}
                        />
                    }
                    if !ctx.props().portal.is_linked() { <ForwardChips
                        session_id={ctx.props().session.id}
                        is_owner={is_forward_owner}
                        refresh={self.forwards_refresh}
                        on_open={self.child_callbacks.open_forward.clone()}
                        on_loaded={self.child_callbacks.forwards_loaded.clone()}
                    /> }
                    if !self.edit_stack_items.is_empty() || self.edit_stack_error.is_some() {
                        <button
                            type="button"
                            class={classes!(
                                "session-header-action",
                                "work-queue-action",
                                work_queue_active.then_some("active"),
                            )}
                            title={if queue_open { "Hide work queue" } else { "View work queue" }}
                            aria-controls="session-work-queue"
                            aria-expanded={queue_open.to_string()}
                            onclick={ctx.link().callback(|_| SessionViewMsg::ToggleEditStackPanel)}
                        >
                            {
                                if pending_work_count > 0 {
                                    format!("Queue {pending_work_count}")
                                } else {
                                    "Queue".to_string()
                                }
                            }
                        </button>
                    }
                    <span class={status_class}>{ ctx.props().session.status.as_str() }</span>
                    if ctx.props().portal.can_write() && ctx.props().session.my_role == shared::SessionRole::Owner
                        && ctx.props().session.launcher_id.is_some()
                        && !matches!(
                            ctx.props().session.agent_type,
                            shared::AgentType::Muse | shared::AgentType::Antigravity
                        )
                    {
                        <button
                            type="button"
                            class="session-header-action"
                            onclick={ctx.link().callback(|_| SessionViewMsg::ShowForkDialog)}
                        >{ "Fork…" }</button>
                    }
                </div>
                <div
                    ref={self.body_ref.clone()}
                    class={classes!(
                    "session-view-body",
                    self.active_surface.is_some().then_some("has-surface"),
                    self.active_surface.as_ref().and_then(|surface| {
                        (surface.mode == SessionSurfaceMode::Fullscreen).then_some("fullscreen")
                    }),
                    self.active_surface.as_ref().and_then(|surface| {
                        surface.collapsed.then_some("surface-collapsed")
                    }),
                    (!self.resize_listeners.is_empty()).then_some("surface-resizing"),
                    )}
                    style={format!("--surface-basis: {:.1}%;", self.surface_split_percent)}
                >
                    <div class="session-view-chat">
                        <div class="session-view-scroll-area">
                            <ContextProvider<CredentialPromptHost> context={CredentialPromptHost(self.credential_prompt_host.clone())}>
                            <div class={classes!("session-view-messages", is_tailing.then_some("is-tailing"))} ref={self.messages_ref.clone()}>
                                if let Some(source_id) = ctx.props().session.forked_from_session_id {
                                    <div class="fork-lineage-card">
                                        { "Forked from " }
                                        <a href={format!("/dashboard?session={source_id}")}>{ shared::short_uuid(&source_id) }</a>
                                        if let Some(point) = &ctx.props().session.fork_point_turn_id {
                                            <span>{ format!(" · turn {point}") }</span>
                                        }
                                        <span>{ " · shared agent history remains on the source launcher" }</span>
                                    </div>
                                }
                                <PluginContextNotice
                                    entries={self.injected_context.clone()}
                                    pending={self.plugin_context_pending}
                                    plugins={self.plugins.clone()}
                                    expanded={self.plugin_notice_expanded}
                                    on_toggle={ctx.link().callback(|_| SessionViewMsg::TogglePluginNotice)}
                                    launcher_id={
                                        (!ctx.props().portal.is_linked()
                                            && ctx.props().session.my_role == shared::SessionRole::Owner)
                                            .then_some(ctx.props().session.launcher_id)
                                            .flatten()
                                    }
                                    working_directory={ctx.props().session.working_directory.clone()}
                                />
                                {
                                    groups.iter().cloned().enumerate().map(|(i, group)| {
                                        let key = group.key(i);
                                        let metrics = presentation.metric_indices[i]
                                            .and_then(|index| self.turn_metrics.get(index))
                                            .cloned();
                                        let muse_live_events = (live_muse_group == Some(i)).then(|| self.muse_live_turn.events.clone());
                                        let animate_thinking = i + 1 == groups.len();
                                        let claude_live_parts = claude_live_parts.clone().filter(|_| live_reply_group == Some(i));
                                        let claude_live_label = claude_live_label.clone().filter(|_| live_reply_group == Some(i));
                                        html! { <MessageGroupRenderer {key} group={group} session_id={ctx.props().session.id} agent_type={ctx.props().session.agent_type} model={ctx.props().session.last_model.clone()} current_user_id={ctx.props().current_user_id.clone()} turn_metrics={metrics} {muse_live_events} {claude_live_parts} {claude_live_label} {animate_thinking} continuation_statuses={self.continuation_statuses.clone()} on_schedule_continuation={on_schedule_continuation.clone()} on_claude_login={on_claude_login.clone()} /> }
                                    }).collect::<Html>()
                                }
                                { for self.pending_sends.iter().enumerate().map(|(i, message)| {
                                    html! { <MessageRenderer key={format!("p{}", i)} message={message.clone()} session_id={ctx.props().session.id} agent_type={ctx.props().session.agent_type} current_user_id={ctx.props().current_user_id.clone()} continuation_statuses={self.continuation_statuses.clone()} on_schedule_continuation={on_schedule_continuation.clone()} on_claude_login={on_claude_login.clone()} /> }
                                })}
                                if live_reply_group.is_none() {
                                    { for self.claude_live_turn.live_messages().map(|live| {
                                        crate::components::renderers::message::render_live_assistant(live, masked, session_id)
                                    })}
                                }
                                { self.item_previews.view(session_id) }
                                if let Some(tree) = unmatched_muse_tree {
                                    <div class="claude-message assistant-message muse-task-card muse-live-card">
                                        <div class="message-header">
                                            <span class="message-type-badge assistant">{ "Muse" }</span>
                                        </div>
                                        <div class="message-body">
                                            { crate::components::renderers::muse::render_task_tree(&tree) }
                                        </div>
                                    </div>
                                }
                                <LiveStatus
                                    on_register={self.child_callbacks.live_status_register.clone()}
                                    on_rendered={self.child_callbacks.live_status_rendered.clone()}
                                />
                            </div>
                            </ContextProvider<CredentialPromptHost>>
                            if !is_tailing {
                                <button
                                    class="jump-to-live-pill"
                                    onclick={on_jump_to_live}
                                    title="Resume live tailing of new messages"
                                >
                                    { "Jump to live ↓" }
                                </button>
                            }
                            { self.render_tasks_panel() }
                        </div>

                        <div class="session-credential-prompts" ref={self.credential_prompt_host.clone()} />
                        { self.render_permission_handler(ctx) }
                        { render_session_failure(ctx.props(), Self::session_key(ctx)) }
                        if self.claude_signin_notice.is_some() {
                            { render_claude_signin_notice(&ctx.props().session.hostname, ctx.link().callback(|_| SessionViewMsg::DismissClaudeSignInNotice)) }
                        }
                        { self.render_agent_progress() }
                        { self.render_input_bar(ctx) }
                    </div>
                    if let Some(surface) = self.active_surface.clone() {
                        if surface.mode == SessionSurfaceMode::Split && !surface.collapsed {
                            <div
                                class="session-surface-resize-handle"
                                role="separator"
                                aria-orientation="vertical"
                                title="Resize surface"
                                onpointerdown={ctx.link().callback(SessionViewMsg::SurfaceResizeStart)}
                            />
                        }
                        if let Some(forward) = surface.forward().cloned() {
                            <ForwardSurface
                                session_id={ctx.props().session.id}
                                {surface}
                                {forward}
                                on_close={ctx.link().callback(|_| SessionViewMsg::CloseSurface)}
                                on_toggle_collapsed={ctx.link().callback(|_| SessionViewMsg::ToggleSurfaceCollapsed)}
                                on_toggle_mode={ctx.link().callback(|_| SessionViewMsg::ToggleSurfaceMode)}
                            />
                        } else if surface.is_work_queue() {
                            { self.render_edit_stack_surface(ctx, surface) }
                        } else if surface.is_plugins() {
                            <PluginDiscoverySurface
                                plugins={self.plugins.clone()}
                                error={self.plugin_error.clone()}
                                collapsed={surface.collapsed}
                                fullscreen={surface.mode == SessionSurfaceMode::Fullscreen}
                                on_toggle_collapsed={ctx.link().callback(|_| SessionViewMsg::ToggleSurfaceCollapsed)}
                                on_toggle_mode={ctx.link().callback(|_| SessionViewMsg::ToggleSurfaceMode)}
                                on_close={ctx.link().callback(|_| SessionViewMsg::HidePluginsPanel)}
                                surface_host={
                                    (!ctx.props().portal.is_linked()
                                        && ctx.props().session.my_role == shared::SessionRole::Owner)
                                        .then_some(ctx.props().session.launcher_id)
                                        .flatten()
                                        .map(|launcher| (launcher, ctx.props().session.id))
                                }
                                on_open_forward={ctx.link().callback(SessionViewMsg::OpenForwardSurface)}
                                session_place={(
                                    ctx.props().session.hostname.clone(),
                                    ctx.props().session.working_directory.clone(),
                                )}
                            />
                        }
                    }
                </div>

                if self.show_fork_dialog {
                    <ForkDialog
                        session={ctx.props().session.clone()}
                        on_close={ctx.link().callback(|_| SessionViewMsg::HideForkDialog)}
                    />
                }
                if self.show_claude_login {
                    if let Some(launcher_id) = ctx.props().session.launcher_id {
                        <AgentLoginModal
                            {launcher_id}
                            agent_type={shared::AgentType::Claude}
                            agent_name={"Claude"}
                            on_close={ctx.link().callback(|_| SessionViewMsg::HideClaudeLogin)}
                            on_success={ctx.link().callback(|_| SessionViewMsg::ClaudeSignedIn)}
                        />
                    }
                }
            </div>
            </ContextProvider<PortalClient>>
        }
    }

    /// Agent-driven progress bars, pinned above the input bar so a long job's
    /// progress stays visible while the transcript scrolls. Reuses the upload
    /// bar's track/fill styling; a bar without a fraction is indeterminate.
    pub(super) fn render_agent_progress(&self) -> Html {
        if self.agent_progress.is_empty() {
            return html! {};
        }
        html! {
            <div class="agent-progress">
                { for self.agent_progress.iter().map(|bar| {
                    let name = bar.label.clone().unwrap_or_else(|| bar.id.clone());
                    let (fill_class, fill_style, pct_text, now) = match bar.fraction {
                        Some(fraction) => {
                            let pct = (fraction * 100.0).round() as u32;
                            (
                                "upload-bar-fill",
                                format!("width: {pct}%"),
                                format!("{pct}%"),
                                Some(pct.to_string()),
                            )
                        }
                        None => (
                            "upload-bar-fill indeterminate",
                            String::new(),
                            String::new(),
                            None,
                        ),
                    };
                    html! {
                        <div class="agent-progress-bar" key={bar.id.clone()}>
                            <div class="agent-progress-header">
                                <span class="agent-progress-label">{ name.clone() }</span>
                                <span class="agent-progress-pct">{ pct_text }</span>
                            </div>
                            <div
                                class="upload-bar-track"
                                role="progressbar"
                                aria-label={name}
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow={now}
                            >
                                <div class={fill_class} style={fill_style} />
                            </div>
                        </div>
                    }
                }) }
            </div>
        }
    }

    pub(super) fn render_permission_handler(&self, ctx: &Context<Self>) -> Html {
        if !ctx.props().portal.can_write() || !ctx.props().session.my_role.can_mutate() {
            return html! {};
        }
        let cb = &self.child_callbacks;
        html! {
            <PermissionHandler
                focused={ctx.props().focused}
                on_register={cb.permission_register.clone()}
                on_pending_changed={cb.permission_pending_changed.clone()}
                on_response={cb.permission_response.clone()}
                on_managed_decision={cb.send_frame.clone()}
                home_browser={!ctx.props().portal.is_linked()}
                on_refocus_input={cb.refocus_input.clone()}
            />
        }
    }

    pub(super) fn render_input_bar(&self, ctx: &Context<Self>) -> Html {
        if !ctx.props().portal.can_write() || !ctx.props().session.my_role.can_mutate() {
            return html! { <div class="linked-read-only">{"Read-only connection — commands and permission responses are disabled"}</div> };
        }
        let cb = &self.child_callbacks;
        html! {
            <InputBar
                session_id={ctx.props().session.id}
                agent_type={ctx.props().session.agent_type}
                claude_effort={self.claude_effort.clone()}
                focused={ctx.props().focused}
                ws_connected={self.ws_connected}
                stt_enabled={ctx.props().stt_enabled}
                on_register={cb.input_bar_register.clone()}
                on_send_text={cb.send_text.clone()}
                on_queued={cb.queued.clone()}
                on_send_frame={cb.send_frame.clone()}
                on_upload_prompt={cb.upload_prompt.clone()}
                on_secret_drop={cb.secret_drop.clone()}
                on_upload_error={cb.upload_error.clone()}
            />
        }
    }

    pub(super) fn render_tasks_panel(&self) -> Html {
        html! {
            <TasksPanel on_register={self.child_callbacks.tasks_register.clone()} />
        }
    }

    pub(super) fn dispatch_tasks(&self, msg: TasksInbound) {
        if let Some(ref dispatcher) = self.tasks_dispatcher {
            dispatcher.emit(msg);
        }
    }
}

/// What [`SessionView::group_presentation`] was last computed from, and the result.
pub(super) struct GroupingCache {
    revision: u64,
    agent_type: shared::AgentType,
    current_user_id: Option<String>,
    presentation: Rc<GroupPresentation>,
}

pub(super) struct GroupPresentation {
    groups: Vec<Rc<MessageGroup>>,
    // The Nth terminator is paired with the Nth metric in the current list.
    // Cache positions so a metrics update can use the same group derivation.
    metric_indices: Vec<Option<usize>>,
}

impl SessionView {
    /// Reuse groups and their display metadata until the transcript, agent
    /// type or viewer changes.
    pub(super) fn group_presentation(&self, ctx: &Context<Self>) -> Rc<GroupPresentation> {
        let agent_type = ctx.props().session.agent_type;
        let current_user_id = ctx.props().current_user_id.as_deref();
        let revision = self.messages.revision();
        let mut cache = self.grouped.borrow_mut();
        if let Some(cached) = cache.as_ref().filter(|cached| {
            cached.revision == revision
                && cached.agent_type == agent_type
                && cached.current_user_id.as_deref() == current_user_id
        }) {
            return cached.presentation.clone();
        }
        // Reuse unchanged group pointers so their renderer props stay equal.
        let previous = cache
            .as_ref()
            .map(|cached| cached.presentation.groups.as_slice())
            .unwrap_or_default();
        let groups = reuse_unchanged_groups(
            previous,
            group_messages(&self.messages, agent_type, current_user_id),
        );
        let mut metric_positions = 0..;
        let metric_indices = groups
            .iter()
            .map(|group| {
                if group_is_turn_terminator(group, agent_type) {
                    metric_positions.next()
                } else {
                    None
                }
            })
            .collect();
        let presentation = Rc::new(GroupPresentation {
            groups,
            metric_indices,
        });
        *cache = Some(GroupingCache {
            revision,
            agent_type,
            current_user_id: current_user_id.map(str::to_string),
            presentation: presentation.clone(),
        });
        presentation
    }
}
