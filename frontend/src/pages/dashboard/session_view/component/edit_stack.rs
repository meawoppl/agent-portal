//! The edit stack: queued prompts sent one at a time, and their panel.

use super::*;

pub(super) fn pretty_json(value: &serde_json::Value) -> Option<String> {
    serde_json::to_string_pretty(value).ok()
}

pub(super) fn edit_stack_api_path(session_id: Uuid) -> String {
    format!("/api/sessions/{session_id}/edit-stack")
}

pub(super) fn edit_stack_item_api_path(session_id: Uuid, item_id: Uuid) -> String {
    format!("/api/sessions/{session_id}/edit-stack/{item_id}")
}

pub(super) fn browser_now_iso() -> String {
    js_sys::Date::new_0()
        .to_iso_string()
        .as_string()
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

pub(super) fn elapsed_ms_between(start: &str, end: &str) -> Option<u64> {
    let start = parse_iso_ms_utc(start);
    let end = parse_iso_ms_utc(end);
    if !start.is_finite() || !end.is_finite() {
        return None;
    }
    Some((end - start).max(0.0).round() as u64)
}

pub(super) fn elapsed_ms_since(start: &str, now_ms: f64) -> Option<u64> {
    let start = parse_iso_ms_utc(start);
    if !start.is_finite() || !now_ms.is_finite() {
        return None;
    }
    Some((now_ms - start).max(0.0).round() as u64)
}

pub(super) fn format_edit_stack_elapsed(ms: u64) -> String {
    if ms < 1000 {
        "now".to_string()
    } else {
        shared::fmt::format_duration(ms)
    }
}

pub(super) fn edit_stack_status_label(status: &str) -> &'static str {
    match status {
        "pending" => "Pending",
        "sent" => "Sent",
        "completed" => "Done",
        "failed" => "Failed",
        "dismissed" => "Dismissed",
        _ => "Past",
    }
}

/// A queue item's text preview. An upload notice shows the user's words and
/// a chip per attached file instead of the raw file list.
pub(super) fn edit_stack_body(body: &str) -> Html {
    if !utils::is_non_blank(body) {
        return html! { "(no text note)" };
    }
    let Some(notice) = crate::components::split_upload_notice(body) else {
        return html! { truncate_with_ellipsis(body, EDIT_STACK_BODY_PREVIEW_CHARS) };
    };
    html! {
        <>
            if let Some(text) = notice.user_text {
                { truncate_with_ellipsis(text, EDIT_STACK_BODY_PREVIEW_CHARS) }
            }
            <span class="edit-stack-attachments">
                { for notice.files.iter().map(|file| html! {
                    <span class="upload-chip" title={file.path.to_string()}>
                        <span aria-hidden="true">{ "📎" }</span>
                        <span class="upload-chip-name">{ file.name }</span>
                        <span class="upload-chip-size">{ file.size }</span>
                    </span>
                }) }
            </span>
        </>
    }
}

pub(super) fn next_sent_at_after<'a>(
    items: &'a [EditStackItem],
    item: &EditStackItem,
) -> Option<&'a str> {
    let sent_at = item.sent_at.as_deref()?;
    items
        .iter()
        .filter_map(|candidate| {
            let candidate_sent_at = candidate.sent_at.as_deref()?;
            (candidate_sent_at > sent_at).then_some(candidate_sent_at)
        })
        .min()
}

pub(super) fn edit_stack_elapsed_label(
    item: &EditStackItem,
    items: &[EditStackItem],
    now_ms: f64,
) -> Option<String> {
    match item.status.as_str() {
        "pending" => elapsed_ms_since(&item.created_at, now_ms)
            .map(|ms| format!("queued {}", format_edit_stack_elapsed(ms))),
        "completed" => item
            .sent_at
            .as_deref()
            .and_then(|sent_at| elapsed_ms_between(sent_at, &item.updated_at))
            .map(|ms| format!("took {}", format_edit_stack_elapsed(ms))),
        "failed" => item
            .sent_at
            .as_deref()
            .and_then(|sent_at| elapsed_ms_between(sent_at, &item.updated_at))
            .map(|ms| format!("failed after {}", format_edit_stack_elapsed(ms))),
        "sent" => {
            let sent_at = item.sent_at.as_deref()?;
            next_sent_at_after(items, item)
                .and_then(|next| elapsed_ms_between(sent_at, next))
                .map(|ms| format!("took {}", format_edit_stack_elapsed(ms)))
                .or_else(|| {
                    elapsed_ms_since(sent_at, now_ms)
                        .map(|ms| format!("sent {}", format_edit_stack_elapsed(ms)))
                })
        }
        _ => elapsed_ms_between(&item.created_at, &item.updated_at)
            .map(|ms| format!("open {}", format_edit_stack_elapsed(ms))),
    }
}

pub(super) fn edit_stack_prompt_content(item: &EditStackItem) -> String {
    let mut content = String::new();
    content.push_str("Portal edit-stack annotation.\n\n");
    content.push_str(&format!("Title: {}\n\n", item.title));
    if let Some(source) = item.source.as_ref().and_then(pretty_json) {
        content.push_str("Source:\n```json\n");
        content.push_str(&source);
        content.push_str("\n```\n\n");
    }
    if let Some(context) = item.context.as_ref().and_then(pretty_json) {
        content.push_str("Selected region / view context:\n```json\n");
        content.push_str(&context);
        content.push_str("\n```\n\n");
    }
    if !utils::is_non_blank(&item.body) {
        content.push_str("User note: (no text note provided)\n\n");
    } else {
        content.push_str("User note:\n");
        content.push_str(&item.body);
        content.push_str("\n\n");
    }
    if let Some(image) = item.image_data_url.as_deref() {
        content.push_str("Captured region:\n");
        content.push_str(&format!("![edit-stack capture]({image})\n\n"));
    } else if let Some(url) = item.image_url.as_deref() {
        // Already-dispatched items no longer carry the image inline.
        content.push_str(&format!(
            "Captured region: {url} (portal API, fetch with your session credentials)\n\n"
        ));
    }
    content.push_str(
        "Please handle this single edit-stack item as one focused change. Verify it, then stop so Portal can send the next pending item if requested.",
    );
    content
}

pub(super) fn edit_stack_fetch(ctx: &Context<SessionView>) {
    let link = ctx.link().clone();
    let portal = ctx.props().portal.clone();
    let session_id = ctx.props().session.id;
    spawn_local(async move {
        match portal
            .fetch_json::<EditStackResponse>(&edit_stack_api_path(session_id), On401::Ignore)
            .await
        {
            Ok(data) => link.send_message(SessionViewMsg::EditStackLoaded(data.items)),
            Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                "Could not load edit stack: {err}"
            ))),
        }
    });
}

impl SessionView {
    pub(super) fn send_edit_stack_item(&mut self, item_id: Uuid) -> bool {
        let Some(item) = self
            .edit_stack_items
            .iter()
            .find(|item| item.id == item_id && item.status == "pending")
            .cloned()
        else {
            return false;
        };
        if self.edit_stack_active.is_some() {
            self.edit_stack_send_all = true;
            return true;
        }
        let content = edit_stack_prompt_content(&item);
        let client_msg_id =
            self.dispatch_agent_input(serde_json::Value::String(content), None, None);
        self.edit_stack_active = Some((item.id, client_msg_id));
        self.edit_stack_error = None;
        self.live_status.ephemeral_status = Some(format!("Sent edit-stack item: {}", item.title));
        self.publish_live_status();
        true
    }

    pub(super) fn drain_edit_stack_queue_if_idle(&mut self, ctx: &Context<Self>) {
        if !self.edit_stack_send_all {
            return;
        }
        match edit_stack_dispatch(
            self.messages.iter().map(|message| message.content()),
            ctx.props().session.agent_type,
            &self.edit_stack_items,
            self.edit_stack_active.is_some(),
            self.has_pending_permission,
            !self.pending_sends.is_empty(),
        ) {
            EditStackDispatch::Busy => {}
            EditStackDispatch::Drained => self.edit_stack_send_all = false,
            EditStackDispatch::Send(next_id) => {
                self.send_edit_stack_item(next_id);
            }
        }
    }

    pub(super) fn mark_edit_stack_item_sent(
        &mut self,
        ctx: &Context<Self>,
        item_id: Uuid,
        client_msg_id: Uuid,
    ) {
        if let Some(item) = self
            .edit_stack_items
            .iter_mut()
            .find(|item| item.id == item_id)
        {
            let now = browser_now_iso();
            item.status = "sent".to_string();
            item.sent_client_msg_id = Some(client_msg_id);
            item.sent_at = Some(now.clone());
            item.updated_at = now;
        }
        let session_id = ctx.props().session.id;
        let link = ctx.link().clone();
        let body = UpdateEditStackItemRequest {
            status: Some("sent".to_string()),
            sent_client_msg_id: Some(client_msg_id),
        };
        let portal = ctx.props().portal.clone();
        spawn_local(async move {
            let result = utils::send_json(
                portal.patch(&edit_stack_item_api_path(session_id, item_id)),
                &body,
            )
            .await;
            match result {
                Ok(response) if response.ok() => match response.json::<EditStackResponse>().await {
                    Ok(data) => link.send_message(SessionViewMsg::EditStackLoaded(data.items)),
                    Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                        "Edit-stack response was malformed: {err}"
                    ))),
                },
                Ok(response) => {
                    let message = utils::error_body(response).await;
                    link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                        "Could not update edit-stack item: {message}"
                    )));
                }
                Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                    "Could not update edit-stack item: {err}"
                ))),
            }
        });
    }

    pub(super) fn complete_edit_stack_item(
        &mut self,
        ctx: &Context<Self>,
        item_id: Uuid,
        status: &'static str,
    ) {
        if let Some(item) = self
            .edit_stack_items
            .iter_mut()
            .find(|item| item.id == item_id)
        {
            item.status = status.to_string();
            item.updated_at = browser_now_iso();
        }
        let session_id = ctx.props().session.id;
        let link = ctx.link().clone();
        let body = UpdateEditStackItemRequest {
            status: Some(status.to_string()),
            sent_client_msg_id: None,
        };
        let portal = ctx.props().portal.clone();
        spawn_local(async move {
            let result = utils::send_json(
                portal.patch(&edit_stack_item_api_path(session_id, item_id)),
                &body,
            )
            .await;
            match result {
                Ok(response) if response.ok() => match response.json::<EditStackResponse>().await {
                    Ok(data) => link.send_message(SessionViewMsg::EditStackLoaded(data.items)),
                    Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                        "Edit-stack response was malformed: {err}"
                    ))),
                },
                Ok(response) => {
                    let message = utils::error_body(response).await;
                    link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                        "Could not update edit-stack item: {message}"
                    )));
                }
                Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                    "Could not update edit-stack item: {err}"
                ))),
            }
        });
    }

    pub(super) fn dismiss_edit_stack_item(&mut self, ctx: &Context<Self>, item_id: Uuid) {
        self.edit_stack_items.retain(|item| item.id != item_id);
        if self
            .edit_stack_active
            .is_some_and(|(active_id, _)| active_id == item_id)
        {
            self.edit_stack_active = None;
        }
        let session_id = ctx.props().session.id;
        let link = ctx.link().clone();
        let portal = ctx.props().portal.clone();
        spawn_local(async move {
            match portal
                .delete(&edit_stack_item_api_path(session_id, item_id))
                .send()
                .await
            {
                Ok(response) if response.ok() => match response.json::<EditStackResponse>().await {
                    Ok(data) => link.send_message(SessionViewMsg::EditStackLoaded(data.items)),
                    Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                        "Edit-stack response was malformed: {err}"
                    ))),
                },
                Ok(response) => {
                    let message = utils::error_body(response).await;
                    link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                        "Could not dismiss edit-stack item: {message}"
                    )));
                }
                Err(err) => link.send_message(SessionViewMsg::EditStackRequestFailed(format!(
                    "Could not dismiss edit-stack item: {err}"
                ))),
            }
        });
    }

    pub(super) fn apply_edit_stack_snapshot(&mut self, items: Vec<EditStackItem>) {
        if items.is_empty()
            && self
                .active_surface
                .as_ref()
                .is_some_and(SessionSurface::is_work_queue)
        {
            self.active_surface = None;
            self.edit_stack_panel_open = false;
            self.resize_listeners.clear();
        }
        self.edit_stack_items = items;
        self.edit_stack_error = None;
    }

    pub(super) fn render_edit_stack_surface(
        &self,
        ctx: &Context<Self>,
        surface: SessionSurface,
    ) -> Html {
        let pending_count = self
            .edit_stack_items
            .iter()
            .filter(|item| item.status == "pending")
            .count();
        let past_count = self
            .edit_stack_items
            .iter()
            .filter(|item| item.status != "pending")
            .count();
        let collapsed = surface.collapsed;
        let fullscreen = surface.mode == SessionSurfaceMode::Fullscreen;
        let title = format!("Work queue · {pending_count} pending · {past_count} past");
        let status_class = (pending_count > 0).then_some("is-up");
        let status_title = if pending_count > 0 {
            "Queued work is waiting"
        } else {
            "No pending queued work"
        };
        let toggle_collapsed = ctx
            .link()
            .callback(|_| SessionViewMsg::ToggleSurfaceCollapsed);
        let toggle_mode = ctx.link().callback(|_| SessionViewMsg::ToggleSurfaceMode);
        let close = ctx.link().callback(|_| SessionViewMsg::HideEditStackPanel);

        html! {
            <aside
                id="session-work-queue"
                class={classes!(
                    "session-forward-surface",
                    "session-work-queue-surface",
                    collapsed.then_some("collapsed"),
                    fullscreen.then_some("fullscreen"),
                )}
                aria-label="Work queue"
            >
                <div class="session-forward-toolbar session-work-queue-toolbar">
                    <button
                        type="button"
                        class="surface-icon-button"
                        title={ if collapsed { "Expand work queue" } else { "Collapse work queue" } }
                        onclick={toggle_collapsed}
                    >
                        { if collapsed { "▸" } else { "▾" } }
                    </button>
                    <span class={classes!("surface-status", status_class)} title={status_title}></span>
                    <span class="session-forward-title" title={title.clone()}>{ title }</span>
                    <button
                        type="button"
                        class="surface-icon-button surface-mode-button"
                        title={ if fullscreen { "Return to split view" } else { "Full screen" } }
                        onclick={toggle_mode}
                    >
                        { if fullscreen { "⇲" } else { "⛶" } }
                    </button>
                    <button
                        type="button"
                        class="surface-icon-button surface-close-button"
                        title="Close work queue"
                        onclick={close}
                    >
                        { "×" }
                    </button>
                </div>
                if !collapsed {
                    { self.render_edit_stack_panel(ctx) }
                }
            </aside>
        }
    }

    pub(super) fn render_edit_stack_panel(&self, ctx: &Context<Self>) -> Html {
        let pending = self
            .edit_stack_items
            .iter()
            .filter(|item| item.status == "pending")
            .collect::<Vec<_>>();
        let past = self
            .edit_stack_items
            .iter()
            .filter(|item| item.status != "pending")
            .collect::<Vec<_>>();
        let visible_items = match self.edit_stack_view {
            EditStackView::Pending => pending.clone(),
            EditStackView::Past => past.clone(),
        };
        let creator_count = visible_items
            .iter()
            .map(|item| item.created_by)
            .collect::<HashSet<_>>()
            .len();
        let show_creator = creator_count > 1;
        let busy = matches!(
            edit_stack_dispatch(
                self.messages.iter().map(|message| message.content()),
                ctx.props().session.agent_type,
                &self.edit_stack_items,
                self.edit_stack_active.is_some(),
                self.has_pending_permission,
                !self.pending_sends.is_empty(),
            ),
            EditStackDispatch::Busy
        );
        let active_item = self.edit_stack_active.map(|(item_id, _)| item_id);
        let send_next = ctx
            .link()
            .callback(|_| SessionViewMsg::SendNextEditStackItem);
        let send_all = ctx.link().callback(|_| SessionViewMsg::SendAllEditStack);
        let show_pending = ctx
            .link()
            .callback(|_| SessionViewMsg::ShowPendingEditStack);
        let show_past = ctx.link().callback(|_| SessionViewMsg::ShowPastEditStack);
        let now_ms = js_sys::Date::now();
        let empty_text = match self.edit_stack_view {
            EditStackView::Pending => "No pending work items.",
            EditStackView::Past => "No past work items.",
        };
        html! {
            <section class="edit-stack-panel">
                <div class="edit-stack-header">
                    <div class="edit-stack-title">
                        <span class="edit-stack-kicker">{ "Work queue" }</span>
                        <span class="edit-stack-count">
                            { format!("{} pending · {} past", pending.len(), past.len()) }
                        </span>
                    </div>
                    <div class="edit-stack-actions">
                        <button
                            type="button"
                            class="edit-stack-action"
                            disabled={pending.is_empty() || busy || !ctx.props().portal.can_write()}
                            onclick={send_next}
                        >
                            { "Send next" }
                        </button>
                        <button
                            type="button"
                            class="edit-stack-action primary"
                            disabled={pending.is_empty() || busy || !ctx.props().portal.can_write()}
                            onclick={send_all}
                        >
                            { if self.edit_stack_send_all { "Sending…" } else { "Send all" } }
                        </button>
                    </div>
                </div>
                <div class="edit-stack-tabs" role="tablist" aria-label="Work queue filters">
                    <button
                        type="button"
                        class={classes!("edit-stack-tab", (self.edit_stack_view == EditStackView::Pending).then_some("active"))}
                        onclick={show_pending}
                    >
                        { format!("Pending {}", pending.len()) }
                    </button>
                    <button
                        type="button"
                        class={classes!("edit-stack-tab", (self.edit_stack_view == EditStackView::Past).then_some("active"))}
                        onclick={show_past}
                    >
                        { format!("Past {}", past.len()) }
                    </button>
                </div>
                if let Some(error) = self.edit_stack_error.as_deref() {
                    <div class="edit-stack-error">{ error }</div>
                }
                <div class="edit-stack-list">
                    if visible_items.is_empty() {
                        <div class="edit-stack-empty">{ empty_text }</div>
                    }
                    { visible_items.into_iter().map(|item| {
                        let item_id = item.id;
                        let is_active = active_item == Some(item_id);
                        let image = item
                            .image_url
                            .clone()
                            .or_else(|| item.image_data_url.clone());
                        let body = edit_stack_body(&item.body);
                        let context = item
                            .context
                            .as_ref()
                            .and_then(pretty_json)
                            .map(|value| truncate_with_ellipsis(&value, EDIT_STACK_CONTEXT_PREVIEW_CHARS));
                        let creator = item.created_by_name.clone();
                        let send_one = ctx.link().callback(move |_| SessionViewMsg::SendEditStackItem(item_id));
                        let dismiss = ctx.link().callback(move |_| SessionViewMsg::DismissEditStackItem(item_id));
                        let status_label = edit_stack_status_label(&item.status);
                        let status_class = match item.status.as_str() {
                            "pending" => "pending",
                            "sent" => "sent",
                            "completed" => "completed",
                            "failed" => "failed",
                            "dismissed" => "dismissed",
                            _ => "other",
                        };
                        let elapsed = edit_stack_elapsed_label(item, &self.edit_stack_items, now_ms);
                        html! {
                            <article class={classes!("edit-stack-item", is_active.then_some("active"))} key={item.id.to_string()}>
                                if let Some(src) = image {
                                    <img class="edit-stack-thumb" src={src} alt="Captured annotation region" />
                                } else {
                                    <div class="edit-stack-thumb empty">{ "TXT" }</div>
                                }
                                <div class="edit-stack-item-main">
                                    <div class="edit-stack-item-topline">
                                        <span class="edit-stack-item-title">{ &item.title }</span>
                                        if show_creator {
                                            if let Some(name) = creator {
                                                <span class="edit-stack-creator">{ name }</span>
                                            }
                                        }
                                    </div>
                                    <div class="edit-stack-item-meta">
                                        <span class={classes!("edit-stack-status", status_class)}>
                                            { status_label }
                                        </span>
                                        if let Some(elapsed) = elapsed {
                                            <span class="edit-stack-elapsed">{ elapsed }</span>
                                        }
                                    </div>
                                    <div class="edit-stack-note">{ body }</div>
                                    if let Some(context) = context {
                                        <pre class="edit-stack-context">{ context }</pre>
                                    }
                                </div>
                                <div class="edit-stack-item-actions">
                                    if item.status == "pending" {
                                        <button
                                            type="button"
                                            class="edit-stack-icon-action"
                                            disabled={busy || is_active || !ctx.props().portal.can_write()}
                                            onclick={send_one}
                                            title="Send this item"
                                        >
                                            { "Send" }
                                        </button>
                                    }
                                    <button
                                        type="button"
                                        class="edit-stack-icon-action"
                                        onclick={dismiss}
                                        disabled={!ctx.props().portal.can_write()}
                                        title={ if item.status == "pending" { "Dismiss this item" } else { "Remove this item" } }
                                    >
                                        { if item.status == "pending" { "Dismiss" } else { "Remove" } }
                                    </button>
                                </div>
                            </article>
                        }
                    }).collect::<Html>() }
                </div>
            </section>
        }
    }
}
