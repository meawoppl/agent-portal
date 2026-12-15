//! SessionView component - Main terminal view for a single session
//!
//! Residual orchestrator after the EPIC #809 decomposition: WebSocket
//! connect/reconnect, message-buffer rendering, awaiting-input gate, and
//! glue between the three sub-components (`PermissionHandler`, `TasksPanel`,
//! `InputBar`). Pure helpers (msg-type classification, metadata injection,
//! pending-send reconciliation, autoscroll-transition math) live in
//! `helpers.rs`; task-event derivation lives alongside its consumer in
//! `tasks_panel.rs`.

use super::item_previews::ItemPreviews;
use crate::components::message_renderer::CredentialPromptHost;
use crate::components::message_renderer::{
    reuse_unchanged_groups, MessageGroup, MessageRenderer, RenderedMessage,
};
use crate::components::{
    group_is_turn_terminator, group_messages, ForkDialog, MessageGroupRenderer,
};
use crate::portal_client::{PortalClient, SessionKey};
use crate::utils::{self, On401};
use gloo::events::EventListener;
use gloo::timers::callback::Timeout;
use shared::api::{
    EditStackItem, EditStackResponse, ForwardInfo, PluginContextEntry, PluginInventoryResponse,
    PortalPluginInfo, TurnMetricsResponse, UpdateEditStackItemRequest,
};
use shared::strings::truncate_with_ellipsis;
use shared::{
    ClientToServer, DeliveryMeta, PortalMeta, ReasoningEffort, SendMode, SessionInfo, TurnMetrics,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use uuid::Uuid;
use wasm_bindgen::{closure::Closure, JsCast};
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, KeyboardEvent, MouseEvent, PointerEvent};
use yew::prelude::*;

use super::forward_chips::ForwardChips;
use super::forward_surface::ForwardSurface;
use super::helpers::{
    autoscroll_transition, classify_output_msg_type, clear_completed_tools, edit_stack_dispatch,
    enrich_codex_file_change_permission, ephemeral_summary, parse_iso_ms_utc,
    reconcile_edit_stack_activity, reconcile_pending_sends, running_tool_key,
    update_pending_send_delivery, upsert_tool_progress, ActiveToolProgress, ActivityTag,
    ClaudeLiveTurn, EditStackDispatch, MuseLiveTurn,
};
use super::input_bar::{InputBar, InputBarInbound, UploadDestination, UploadPrompt};
use super::live_status::{LiveStatus, LiveStatusSnapshot};
use super::outbox::Outbox;
use super::permission_handler::{
    build_permission_response, PermissionHandler, PermissionResponseKind, PermissionUpdate,
};
use super::plugin_selector::PluginSelector;
use super::plugin_views::{PluginContextNotice, PluginDiscoverySurface};
use super::session_surface::{
    clamp_split_percent, clear_open_surface, load_open_surface, load_split_percent,
    save_open_surface, save_split_percent, ForwardSurfaceMemory, SessionSurface,
    SessionSurfaceMode,
};
use super::state::{
    advance_replay_watermark, counts_toward_render_limit, deduplicate_secret_notices,
    insert_turn_metrics_sorted, live_render_budget, retain_newest_items_by_cost,
    sort_turn_metrics_by_start, Transcript,
};
use super::tasks_panel::{derive_task_events, TasksInbound, TasksPanel};
use super::types::{PendingPermission, WsSender, MAX_MESSAGES_PER_SESSION};
use super::websocket::{connect_websocket, send_message, SocketLifetime, WsEvent};
use crate::pages::dashboard::types::{MessageData, MessagesResponse};
use crate::pages::settings::agent_login::AgentLoginModal;
use crate::utils::calculate_backoff;

const EDIT_STACK_BODY_PREVIEW_CHARS: usize = 260;
const EDIT_STACK_CONTEXT_PREVIEW_CHARS: usize = 700;
const PLUGIN_NOTICE_STORAGE_PREFIX: &str = "agent_portal.plugin_notice.expanded.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditStackView {
    Pending,
    Past,
}

/// Props for the SessionView component
#[derive(Properties, PartialEq)]
pub struct SessionViewProps {
    pub session: SessionInfo,
    /// The portal hosting `session`; every session-scoped request and the
    /// session socket resolve against it, and descendants inherit it as the
    /// `PortalClient` context.
    pub portal: PortalClient,
    pub focused: bool,
    #[prop_or_default]
    pub attention: Option<shared::api::SessionAttention>,
    pub on_connected_change: Callback<(SessionKey, bool)>,
    pub on_renamed: Callback<()>,
    #[allow(clippy::type_complexity)]
    pub on_branch_change: Callback<(
        SessionKey,
        Option<String>,
        Option<String>,
        Option<String>,
        Vec<shared::PrRef>,
    )>,
    #[prop_or_default]
    pub on_activity: Callback<(SessionKey, ActivityTag, f64)>,
    /// `(sender, receiver, timestamp)`; an agent message never crosses
    /// portals, so the sender is keyed on this session's connection.
    #[prop_or_default]
    pub on_agent_message: Callback<(SessionKey, SessionKey, f64)>,
    #[prop_or_default]
    pub current_user_id: Option<String>,
    #[prop_or(0)]
    pub interrupt_signal: u32,
    /// Bumped by the dashboard when nav-mode `G` is pressed; the focused session
    /// jumps its transcript to the newest message and resumes live tailing.
    #[prop_or(0)]
    pub jump_to_latest_signal: u32,
    /// Whether the server can transcribe audio (`AppConfig::stt_enabled`).
    /// Forwarded to the voice button, which picks its capture strategy from it.
    #[prop_or(false)]
    pub stt_enabled: bool,
    /// Why this session's agent isn't running, when its owner's dashboard
    /// learned it (`ClientWsState::session_failures`); members never get one.
    #[prop_or_default]
    pub failure: Option<crate::hooks::SessionFailure>,
    #[prop_or_default]
    pub on_dismiss_failure: Callback<SessionKey>,
    /// Told when a sign-in to an agent finishes from this view, so views of
    /// computers' sign-in state re-probe.
    #[prop_or_default]
    pub on_agent_auth_changed: Callback<()>,
    /// Successful launches the owner's dashboard has seen for this session
    /// (`ClientWsState::session_launches`).
    #[prop_or_default]
    pub launch_count: u32,
}

/// Whether the agent was relaunched since a sign-in: a new process reads the
/// new sign-in. Only a successful launch counts; a socket reconnecting to the
/// same process (going active again after an outage) is not one.
fn relaunched_since(launches_at_sign_in: u32, launches_now: u32) -> bool {
    launches_now != launches_at_sign_in
}

/// The note after a sign-in to Claude from this session: plain text, scoped
/// to this view, with a dismiss.
fn render_claude_signin_notice(hostname: &str, on_dismiss: Callback<MouseEvent>) -> Html {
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
fn render_session_failure(props: &SessionViewProps, session: SessionKey) -> Html {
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

fn optimistic_user_message(
    content: &str,
    created_at: &str,
    client_msg_id: Uuid,
) -> RenderedMessage {
    RenderedMessage::local(
        shared::LocalFrame::user(content),
        Some(PortalMeta {
            source_created_at: None,
            created_at: Some(created_at.to_string()),
            source: None,
            delivery: Some(DeliveryMeta {
                client_msg_id,
                stage: None,
                message: None,
                queued: false,
            }),
        }),
    )
}

fn is_mobile_surface_viewport() -> bool {
    web_sys::window()
        .and_then(|window| window.inner_width().ok())
        .and_then(|value| value.as_f64())
        .is_some_and(|width| width < 700.0)
}

fn pretty_json(value: &serde_json::Value) -> Option<String> {
    serde_json::to_string_pretty(value).ok()
}

fn edit_stack_api_path(session_id: Uuid) -> String {
    format!("/api/sessions/{session_id}/edit-stack")
}

fn edit_stack_item_api_path(session_id: Uuid, item_id: Uuid) -> String {
    format!("/api/sessions/{session_id}/edit-stack/{item_id}")
}

fn browser_now_iso() -> String {
    js_sys::Date::new_0()
        .to_iso_string()
        .as_string()
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

fn elapsed_ms_between(start: &str, end: &str) -> Option<u64> {
    let start = parse_iso_ms_utc(start);
    let end = parse_iso_ms_utc(end);
    if !start.is_finite() || !end.is_finite() {
        return None;
    }
    Some((end - start).max(0.0).round() as u64)
}

fn elapsed_ms_since(start: &str, now_ms: f64) -> Option<u64> {
    let start = parse_iso_ms_utc(start);
    if !start.is_finite() || !now_ms.is_finite() {
        return None;
    }
    Some((now_ms - start).max(0.0).round() as u64)
}

fn format_edit_stack_elapsed(ms: u64) -> String {
    if ms < 1000 {
        "now".to_string()
    } else {
        shared::fmt::format_duration(ms)
    }
}

fn edit_stack_status_label(status: &str) -> &'static str {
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
fn edit_stack_body(body: &str) -> Html {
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

fn next_sent_at_after<'a>(items: &'a [EditStackItem], item: &EditStackItem) -> Option<&'a str> {
    let sent_at = item.sent_at.as_deref()?;
    items
        .iter()
        .filter_map(|candidate| {
            let candidate_sent_at = candidate.sent_at.as_deref()?;
            (candidate_sent_at > sent_at).then_some(candidate_sent_at)
        })
        .min()
}

fn edit_stack_elapsed_label(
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

fn edit_stack_prompt_content(item: &EditStackItem) -> String {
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

fn edit_stack_fetch(ctx: &Context<SessionView>) {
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

fn plugin_notice_storage_key(session_id: Uuid) -> String {
    format!("{PLUGIN_NOTICE_STORAGE_PREFIX}{session_id}")
}

fn load_plugin_notice_expanded(session_id: Uuid, portal: &PortalClient) -> bool {
    let Some(key) = portal.storage_key(&plugin_notice_storage_key(session_id)) else {
        return false;
    };
    utils::storage_get(&key).as_deref() == Some("true")
}

fn save_plugin_notice_expanded(session_id: Uuid, expanded: bool, portal: &PortalClient) {
    let Some(key) = portal.storage_key(&plugin_notice_storage_key(session_id)) else {
        return;
    };
    utils::storage_set(&key, if expanded { "true" } else { "false" });
}

/// Messages for the SessionView component
pub enum SessionViewMsg {
    /// A permission answer was given; hand focus back to the textarea via
    /// the `InputBar`'s dispatcher.
    RefocusInput,
    LoadHistory(Vec<MessageData>, Option<String>),
    ReceivedOutput(RenderedMessage),
    WebSocketConnected(WsSender),
    WebSocketError(String),
    AttemptReconnect,
    BranchChanged(
        Option<String>,
        Option<String>,
        Option<String>,
        Vec<shared::PrRef>,
    ),
    /// PermissionHandler is mounted and handed us its inbound-request
    /// dispatcher. We store it so live `WsEvent::Permission` frames can be
    /// forwarded without the parent owning any permission state.
    PermissionDispatcherRegistered(Callback<PermissionUpdate>),
    /// PermissionHandler reports a transition in its pending state. We
    /// track the flag to keep queued prompts from bypassing a permission.
    PermissionPendingChanged(bool),
    /// PermissionHandler emitted a typed answer for the user. We translate
    /// it into the wire frame here so the WS plumbing stays in this file.
    PermissionAnswered(String, PermissionResponseKind),
    /// Handle WebSocket event from connection
    WsEvent(WsEvent),
    /// The status strip registered its snapshot dispatcher.
    LiveStatusRegistered(Callback<LiveStatusSnapshot>),
    /// The status strip rendered and may have changed the tail height.
    LiveStatusRendered,
    /// TasksPanel is mounted and handed us its inbound-event dispatcher.
    /// We store it so live `WsEvent::Output` task events and REST replay
    /// task events can be forwarded without the parent owning any task
    /// state.
    TasksDispatcherRegistered(Callback<TasksInbound>),
    /// InputBar is mounted and handed us its inbound-event dispatcher. We
    /// store it so `PermissionHandler`'s "refocus textarea after answer"
    /// hook can be forwarded through to the bar without the parent owning
    /// the textarea `NodeRef`.
    InputBarDispatcherRegistered(Callback<InputBarInbound>),
    /// InputBar emitted a plain-text submission with the chosen send mode.
    /// We translate this into the optimistic local echo + the WS
    /// `ClientToServer::ClaudeInput` frame.
    SendText(String, SendMode, Option<ReasoningEffort>),
    /// InputBar emitted a raw WS frame (used by the file-upload pipeline
    /// for `FileUploadStart` / `FileUploadChunk`). We just forward it over
    /// the WebSocket.
    SendFrame(ClientToServer),
    /// InputBar finished emitting upload chunks and hands us the composed
    /// prompt plus the upload ids it references. We hold the prompt until
    /// every id commits (`WsEvent::UploadResult`), then release it to its
    /// destination: an agent input, or back to the bar to queue.
    UploadPrompt(UploadPrompt),
    /// InputBar refused or could not read an upload; nothing was sent.
    UploadError(String),
    SecretDrop {
        upload_id: String,
        file_size: u64,
        reasoning_effort: Option<ReasoningEffort>,
    },
    /// Open a session-owned surface for the selected forwarded app.
    OpenForwardSurface(ForwardInfo),
    /// The forward chip strip fetched the current forward set.
    ForwardsLoaded(Vec<ForwardInfo>),
    PluginInventoryLoaded((Uuid, PluginInventoryResponse)),
    TogglePluginsPanel,
    HidePluginsPanel,
    TogglePluginNotice,
    EditStackLoaded(Vec<EditStackItem>),
    EditStackRequestFailed(String),
    ToggleEditStackPanel,
    HideEditStackPanel,
    ShowPendingEditStack,
    ShowPastEditStack,
    SendNextEditStackItem,
    SendEditStackItem(Uuid),
    SendAllEditStack,
    DismissEditStackItem(Uuid),
    /// Close the active session surface.
    CloseSurface,
    ToggleSurfaceCollapsed,
    ToggleSurfaceMode,
    SurfaceResizeStart(PointerEvent),
    SurfaceResizeTo(f64),
    SurfaceResizeEnd,
    EscapeSurface,
    /// The upload-commit wait expired: report the failure and drop the held
    /// prompt rather than announce a file the host never confirmed.
    UploadCommitTimeout,
    /// Send an interrupt to stop the current Claude response
    Interrupt,
    /// Scroll listener reports the current at-bottom state. The `update()`
    /// arm flips `should_autoscroll` and re-renders only when the value
    /// changes, so the closure can dispatch on every scroll event without
    /// per-event re-renders.
    AutoscrollChanged(bool),
    /// User clicked the "Jump to live" pill: resume tailing and scroll to bottom.
    JumpToLive,
    /// REST hydration of historical per-turn metrics finished (PR 2 of N).
    /// Replaces any current buffer with the freshly-fetched list — fired
    /// once per session load alongside the existing `LoadHistory` path.
    LoadTurnMetrics(Vec<TurnMetrics>),
    /// Live per-turn metrics frame arrived over the WS (PR 2 of N). Inserted
    /// into `turn_metrics` in `started_at`-sorted order, deduping by `id`
    /// so a backfill-then-broadcast pair (or a duplicate replay) collapses.
    TurnMetricsReceived(Box<TurnMetrics>),
    ScheduleLimitContinuation(Uuid),
    ContinuationStatus(Uuid, String),
    ShowForkDialog,
    HideForkDialog,
    ShowClaudeLogin,
    HideClaudeLogin,
    /// A sign-in to Claude finished from this view.
    ClaudeSignedIn,
    DismissClaudeSignInNotice,
}

/// SessionView - Main terminal view for a single session
/// How long to wait for the agent host to confirm an upload before giving up
/// on the message. The file is relayed browser → backend → host after the
/// browser has finished sending, so a fixed wait dropped large files that
/// were still arriving. Allow 45 s plus 32 KiB/s, capped at 15 minutes.
fn upload_commit_timeout_ms(total_bytes: u64) -> u32 {
    const BASE_MS: u64 = 45_000;
    const MIN_BYTES_PER_SEC: u64 = 32 * 1024;
    const MAX_MS: u64 = 15 * 60 * 1000;
    let transfer_ms = total_bytes.saturating_mul(1000) / MIN_BYTES_PER_SEC;
    BASE_MS.saturating_add(transfer_ms).min(MAX_MS) as u32
}

/// A composed upload prompt held back until every file it references has
/// been committed on the proxy host (#939 phase 4).
struct PendingUploadPrompt {
    remaining: std::collections::HashSet<String>,
    content: String,
    reasoning_effort: Option<ReasoningEffort>,
    destination: UploadDestination,
    /// Fails the held prompt if the host never confirms every upload within
    /// this window. Cancelled by drop.
    _timeout: Timeout,
}

struct PendingSecretDrop {
    upload_id: String,
    file_size: u64,
    reasoning_effort: Option<ReasoningEffort>,
    _timeout: Timeout,
}

pub struct SessionView {
    socket_lifetime: SocketLifetime,
    messages: Transcript,
    /// Message grouping for `messages`, reused until the transcript, agent
    /// type or viewer changes (see [`Transcript`]).
    grouped: RefCell<Option<GroupingCache>>,
    ws_connected: bool,
    ws_sender: Option<WsSender>,
    /// Unacked `AgentInput` frames, resent on reconnect so inputs typed while
    /// the socket is down aren't silently dropped. See [`Outbox`].
    outbox: Outbox,
    /// See [`PendingUploadPrompt`].
    pending_upload_prompt: Option<PendingUploadPrompt>,
    pending_secret_drop: Option<PendingSecretDrop>,
    /// Upload outcomes that arrived before the prompt handoff (a small
    /// file can commit while later files are still streaming). Bounded;
    /// consumed by `handle_upload_prompt`.
    early_upload_results: std::collections::HashMap<String, shared::FileUploadResultFields>,
    messages_ref: NodeRef,
    credential_prompt_host: NodeRef,
    should_autoscroll: bool,
    #[allow(dead_code)]
    scroll_listener: Option<Closure<dyn Fn()>>,
    /// Dispatcher into the mounted `PermissionHandler`. Stored once at child
    /// `create` time via `PermissionDispatcherRegistered`; live permission
    /// frames off the wire are forwarded through it so this component holds
    /// zero permission UI state itself.
    permission_dispatcher: Option<Callback<PermissionUpdate>>,
    /// Mirror of the handler's pending state, kept in sync via
    /// `PermissionPendingChanged`. Blocks queued input while approval is pending.
    has_pending_permission: bool,
    /// Snapshot of the last permission request forwarded to the handler.
    /// Kept so the wire-frame translation in `PermissionAnswered` can read
    /// the original `input` / `permission_suggestions` without the child
    /// having to echo them back across the callback.
    last_permission_request: Option<PendingPermission>,
    reconnect_attempt: u32,
    #[allow(dead_code)]
    reconnect_timer: Option<Timeout>,
    last_message_timestamp: Option<String>,
    /// Dispatcher into the mounted `TasksPanel`. Stored once at child
    /// `create` time via `TasksDispatcherRegistered`; live task events
    /// derived from `WsEvent::Output` and replay events derived from the
    /// REST `LoadHistory` path are forwarded through it so this component
    /// holds zero task UI state itself.
    tasks_dispatcher: Option<Callback<TasksInbound>>,
    /// Dispatcher into the mounted `InputBar`. Stored once at child
    /// `create` time via `InputBarDispatcherRegistered`; used to forward
    /// `PermissionHandler`'s "refocus textarea after answer" event so this
    /// component holds zero textarea / upload / send-mode state itself.
    input_bar_dispatcher: Option<Callback<InputBarInbound>>,
    claude_effort: shared::claude_effort::ClaudeEffortStatus,
    /// Messages sent but not yet confirmed by the server echo
    pending_sends: Vec<RenderedMessage>,
    /// Per-turn performance metrics, sorted by `started_at ASC` (PR 2 of N).
    /// Hydrated by `LoadTurnMetrics` on initial REST load and topped up by
    /// `TurnMetricsReceived` on every live WS frame. Joined to terminator
    /// messages in `view()` by ordering: the Nth terminator card pairs
    /// with the Nth entry. The proxy-emit shape does not populate
    /// `user_message_id` yet, so a key-based join would fail on every row. Vec rather than HashMap
    /// because the join walk is sequential — a HashMap with a positional
    /// counter would buy nothing.
    turn_metrics: Vec<TurnMetrics>,
    /// Shared with every message group by `Rc`, so prop comparison is a
    /// pointer check and only a real status change re-renders the groups.
    continuation_statuses: Rc<HashMap<Uuid, String>>,
    /// Built once: a `Callback` compares by identity, so one rebuilt per
    /// `view()` made every message group's props unequal on every render.
    on_schedule_continuation: Callback<Uuid>,
    on_claude_login: Callback<()>,
    child_callbacks: ChildCallbacks,
    /// Keep the latest snapshot across events processed before registration.
    live_status: LiveStatusSnapshot,
    live_status_dispatcher: Option<Callback<LiveStatusSnapshot>>,
    /// Agent-driven progress bars (`agent-portal progress`), replaced wholesale
    /// by each `WsEvent::AgentProgress` snapshot.
    agent_progress: Vec<shared::api::ProgressBar>,
    /// Muse's current ephemeral turn, replayed over the matching persisted
    /// task tree so live work updates the same card instead of a bottom bar.
    muse_live_turn: MuseLiveTurn,
    /// Claude's still-streaming reply, from ephemeral `stream_event` frames;
    /// rendered after the transcript until the durable frames replace it.
    claude_live_turn: ClaudeLiveTurn,
    item_previews: ItemPreviews,
    /// Monotonic tick bumped on every `ForwardsChanged` frame; passed to the
    /// forward-chip strip as a prop so it refetches (docs/PORT_FORWARDING.md).
    forwards_refresh: u32,
    /// One-shot hint from an explicit agent forward registration. The surface
    /// opens only after the authoritative REST refetch returns its metadata.
    open_forward_on_load: bool,
    /// Persisted surface layout waiting for the live forward list to validate
    /// its port and provide a fresh URL.
    pending_surface_restore: Option<ForwardSurfaceMemory>,
    active_surface: Option<SessionSurface>,
    plugins: Vec<PortalPluginInfo>,
    /// What the running process was launched with, recorded by the launcher.
    injected_context: Vec<PluginContextEntry>,
    /// A posted plugin change hasn't reached the agent yet.
    plugin_context_pending: bool,
    plugin_error: Option<String>,
    plugin_notice_expanded: bool,
    edit_stack_items: Vec<EditStackItem>,
    edit_stack_active: Option<(Uuid, Uuid)>,
    edit_stack_send_all: bool,
    edit_stack_error: Option<String>,
    edit_stack_panel_open: bool,
    edit_stack_view: EditStackView,
    surface_split_percent: f64,
    body_ref: NodeRef,
    resize_listeners: Vec<EventListener>,
    #[allow(dead_code)]
    surface_escape_listener: Option<EventListener>,
    show_fork_dialog: bool,
    show_claude_login: bool,
    /// After a sign-in to Claude from this view: the launch count then, kept
    /// until a later successful launch (or a dismissal), since the running
    /// agent may still hold the credentials it started with.
    claude_signin_notice: Option<u32>,
}

impl Component for SessionView {
    type Message = SessionViewMsg;
    type Properties = SessionViewProps;

    fn create(ctx: &Context<Self>) -> Self {
        let socket_lifetime = SocketLifetime::default();
        let link = ctx.link().clone();
        let session_id = ctx.props().session.id;
        let escape_link = ctx.link().clone();
        let surface_escape_listener = web_sys::window().and_then(|window| {
            window.document().map(|document| {
                EventListener::new(&document, "keydown", move |event| {
                    let Some(event) = event.dyn_ref::<KeyboardEvent>() else {
                        return;
                    };
                    if event.key() == "Escape" {
                        escape_link.send_message(SessionViewMsg::EscapeSurface);
                    }
                })
            })
        });

        edit_stack_fetch(ctx);

        // Hydrate the per-turn metrics buffer in its own task, off the
        // history→WebSocket critical path (#1915): metrics only feed the
        // chip-strip footer for past turns, so they must never delay live
        // connectivity. Failure is non-fatal — the footer simply stays empty
        // for past turns; live broadcasts still populate the buffer.
        {
            let link = link.clone();
            let portal = ctx.props().portal.clone();
            spawn_local(async move {
                if let Ok(data) = portal
                    .fetch_json::<TurnMetricsResponse>(
                        &format!("/api/sessions/{}/turn-metrics", session_id),
                        On401::Ignore,
                    )
                    .await
                {
                    link.send_message(SessionViewMsg::LoadTurnMetrics(data.metrics));
                }
            });
        }

        // Fetch existing messages via REST, then connect WebSocket. History
        // must precede the socket: its newest timestamp becomes the
        // `replay_after` watermark that keeps the server replay to a delta.
        let portal = ctx.props().portal.clone();
        let lifetime = socket_lifetime.clone();
        socket_lifetime.spawn(async move {
            let mut last_message_time: Option<String> = None;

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
                last_message_time = data.messages.last().map(|m| m.created_at.clone());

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

        Self {
            socket_lifetime,
            messages: Transcript::default(),
            grouped: RefCell::default(),
            ws_connected: false,
            ws_sender: None,
            outbox: Outbox::default(),
            pending_upload_prompt: None,
            pending_secret_drop: None,
            early_upload_results: HashMap::new(),
            messages_ref: NodeRef::default(),
            credential_prompt_host: NodeRef::default(),
            should_autoscroll: true,
            scroll_listener: None,
            permission_dispatcher: None,
            has_pending_permission: false,
            last_permission_request: None,
            reconnect_attempt: 0,
            reconnect_timer: None,
            last_message_timestamp: None,
            tasks_dispatcher: None,
            input_bar_dispatcher: None,
            claude_effort: Default::default(),
            pending_sends: Vec::new(),
            turn_metrics: Vec::new(),
            continuation_statuses: Rc::default(),
            on_schedule_continuation: ctx
                .link()
                .callback(SessionViewMsg::ScheduleLimitContinuation),
            on_claude_login: ctx.link().callback(|_| SessionViewMsg::ShowClaudeLogin),
            child_callbacks: ChildCallbacks::new(ctx.link()),
            live_status: LiveStatusSnapshot::default(),
            live_status_dispatcher: None,
            agent_progress: Vec::new(),
            muse_live_turn: MuseLiveTurn::default(),
            claude_live_turn: ClaudeLiveTurn::default(),
            item_previews: ItemPreviews::default(),
            forwards_refresh: 0,
            open_forward_on_load: false,
            pending_surface_restore: load_open_surface(session_id, &ctx.props().portal),
            active_surface: None,
            plugins: Vec::new(),
            injected_context: Vec::new(),
            plugin_context_pending: false,
            plugin_error: None,
            plugin_notice_expanded: load_plugin_notice_expanded(session_id, &ctx.props().portal),
            edit_stack_items: Vec::new(),
            edit_stack_active: None,
            edit_stack_send_all: false,
            edit_stack_error: None,
            edit_stack_panel_open: false,
            edit_stack_view: EditStackView::Pending,
            surface_split_percent: load_split_percent(session_id, &ctx.props().portal),
            body_ref: NodeRef::default(),
            resize_listeners: Vec::new(),
            surface_escape_listener,
            show_fork_dialog: false,
            show_claude_login: false,
            claude_signin_notice: None,
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        if ctx.props().session.id != old_props.session.id {
            self.active_surface = None;
            self.plugins.clear();
            self.plugin_error = None;
            self.plugin_notice_expanded =
                load_plugin_notice_expanded(ctx.props().session.id, &ctx.props().portal);
            self.edit_stack_items.clear();
            self.edit_stack_active = None;
            self.edit_stack_send_all = false;
            self.edit_stack_error = None;
            self.edit_stack_panel_open = false;
            self.edit_stack_view = EditStackView::Pending;
            self.open_forward_on_load = false;
            self.pending_surface_restore =
                load_open_surface(ctx.props().session.id, &ctx.props().portal);
            self.surface_split_percent =
                load_split_percent(ctx.props().session.id, &ctx.props().portal);
            self.claude_signin_notice = None;
            edit_stack_fetch(ctx);
        } else if self
            .claude_signin_notice
            .is_some_and(|at| relaunched_since(at, ctx.props().launch_count))
        {
            self.claude_signin_notice = None;
        }

        // Detect interrupt signal change on the focused session. Textarea
        // focus on focused-transition is owned by `InputBar` (it sees the
        // `focused` prop directly through its own `changed()`).
        if ctx.props().focused
            && ctx.props().interrupt_signal != old_props.interrupt_signal
            && ctx.props().interrupt_signal > 0
        {
            ctx.link().send_message(SessionViewMsg::Interrupt);
        }

        // Nav-mode `G` on the focused session: jump to the newest message and
        // resume live tailing. Same counter-prop pattern as `interrupt_signal`.
        if ctx.props().focused
            && ctx.props().jump_to_latest_signal != old_props.jump_to_latest_signal
            && ctx.props().jump_to_latest_signal > 0
        {
            ctx.link().send_message(SessionViewMsg::JumpToLive);
        }

        true
    }

    fn rendered(&mut self, ctx: &Context<Self>, first_render: bool) {
        // Textarea focus + content restoration are owned by `InputBar`.

        if let Some(element) = self.messages_ref.cast::<Element>() {
            // A receipt is valid only after this exact completed response has
            // arrived in the transcript. Selecting a loading/hidden view is not reading it.
            let rendered = ctx
                .props()
                .attention
                .as_ref()
                .filter(|reply| {
                    reply.reply_at.as_deref().is_some_and(|at| {
                        self.messages
                            .iter()
                            .any(|m| m.raw_iso().is_some_and(|raw| same_reply_time(raw, at)))
                    })
                })
                .and_then(|reply| reply.reply_id);
            if let Some(id) = rendered {
                let _ = element.set_attribute("data-rendered-reply", &id.to_string());
            } else {
                let _ = element.remove_attribute("data-rendered-reply");
            }

            if first_render {
                let element_clone = element.clone();
                let link = ctx.link().clone();

                let closure = Closure::new(move || {
                    let scroll_top = element_clone.scroll_top();
                    let scroll_height = element_clone.scroll_height();
                    let client_height = element_clone.client_height();
                    let at_bottom = scroll_height - scroll_top - client_height < 50;
                    link.send_message(SessionViewMsg::AutoscrollChanged(at_bottom));
                });

                let _ = element
                    .add_event_listener_with_callback("scroll", closure.as_ref().unchecked_ref());

                self.scroll_listener = Some(closure);
            }

            self.follow_transcript_tail(&element);
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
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
                self.claude_signin_notice = Some(ctx.props().launch_count);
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
                self.edit_stack_items = items;
                self.edit_stack_error = None;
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

    fn destroy(&mut self, _ctx: &Context<Self>) {
        self.socket_lifetime.close();
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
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
            super::helpers::live_reply_group(groups, !self.pending_sends.is_empty())
                .filter(|_| self.claude_live_turn.live_messages().next().is_some());
        let claude_live_parts = live_reply_group.map(|_| {
            Rc::new(
                self.claude_live_turn
                    .live_messages()
                    .flat_map(|live| {
                        crate::components::message_renderer::render_live_assistant_parts(
                            live, masked, session_id,
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        });
        let claude_live_label = live_reply_group.and_then(|_| {
            self.claude_live_turn
                .live_messages()
                .find_map(crate::components::message_renderer::live_assistant_label)
        });
        let unmatched_muse_tree = if ctx.props().session.agent_type == shared::AgentType::Muse
            && !self.muse_live_turn.events.is_empty()
            && live_muse_group.is_none()
        {
            let mut tree = crate::components::muse_renderer::TaskTree::default();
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
                    if let Some(model) = ctx.props().session.last_model.as_deref() {
                        <span class="session-model" title="Model this session last reported">
                            { model }
                        </span>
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
                    if !ctx.props().portal.is_linked() && is_forward_owner {
                        <super::spawn_controls::SpawnControls key={ctx.props().session.id.to_string()} session_id={ctx.props().session.id} />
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
                                        crate::components::message_renderer::render_live_assistant(live, masked, session_id)
                                    })}
                                }
                                { self.item_previews.view(session_id) }
                                if let Some(tree) = unmatched_muse_tree {
                                    <div class="claude-message assistant-message muse-task-card muse-live-card">
                                        <div class="message-header">
                                            <span class="message-type-badge assistant">{ "Muse" }</span>
                                        </div>
                                        <div class="message-body">
                                            { crate::components::muse_renderer::render_task_tree(&tree) }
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
}

// Helper methods extracted from the main impl
impl SessionView {
    fn follow_transcript_tail(&self, element: &Element) {
        if !self.should_autoscroll {
            return;
        }

        // Thinking ticks and stream updates can repaint without changing the
        // transcript height. Leave the scroll offset alone on those renders.
        let bottom = element.scroll_height() - element.client_height();
        if bottom - element.scroll_top() > 1 {
            element.set_scroll_top(bottom);
        }
    }

    /// This session's key on the portal hosting it; every callback the
    /// dashboard files per-session state under carries it.
    fn session_key(ctx: &Context<Self>) -> SessionKey {
        ctx.props().portal.session_key(ctx.props().session.id)
    }

    fn claude_login_callback(&self, ctx: &Context<Self>) -> Option<Callback<()>> {
        (!ctx.props().portal.is_linked()
            && ctx.props().session.agent_type == shared::AgentType::Claude
            && ctx.props().session.my_role == shared::SessionRole::Owner
            && ctx.props().session.launcher_id.is_some())
        .then(|| self.on_claude_login.clone())
    }

    fn handle_ws_event(&mut self, ctx: &Context<Self>, event: WsEvent) -> bool {
        match event {
            WsEvent::Connected(sender) => {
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
                    if let Ok(output) =
                        serde_json::from_str::<shared::ClaudeOutput>(message.content())
                    {
                        self.observe_claude_effort(message.content(), &output);
                    }
                }
                let buffer = self.messages.edit();
                buffer.extend(messages);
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
                self.edit_stack_items = items;
                self.edit_stack_error = None;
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
                if let Ok(shared::ClaudeOutput::System(system)) =
                    serde_json::from_value(payload.clone())
                {
                    if let Some(status) = system.as_permission_check_status() {
                        super::helpers::update_permission_checks(
                            &mut self.live_status.permission_checks,
                            &status,
                        );
                        self.publish_live_status();
                        return false;
                    }
                }
                if payload.get("type").and_then(|value| value.as_str()) == Some("prompt_suggestion")
                {
                    if let Ok(shared::ClaudeOutput::PromptSuggestion(suggestion)) =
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

    /// InputBar handed over the composed upload prompt: consume any commit
    /// results that raced ahead of the handoff, then either dispatch
    /// immediately, fail loudly, or hold for the outstanding ids (#939).
    fn handle_upload_prompt(&mut self, ctx: &Context<Self>, prompt: UploadPrompt) -> bool {
        let UploadPrompt {
            content,
            upload_ids,
            reasoning_effort,
            total_bytes,
            destination,
        } = prompt;
        let mut remaining: std::collections::HashSet<String> = upload_ids.into_iter().collect();
        let mut early_failure: Option<String> = None;
        remaining.retain(|id| match self.early_upload_results.remove(id) {
            Some(fields) if fields.success => false,
            Some(fields) => {
                early_failure = Some(fields.error.unwrap_or_else(|| "upload failed".to_string()));
                true
            }
            None => true,
        });
        self.early_upload_results.clear();

        if let Some(err) = early_failure {
            self.push_upload_error(&err);
            return true;
        }
        if remaining.is_empty() {
            self.release_upload(content, reasoning_effort, destination);
            return true;
        }

        let link = ctx.link().clone();
        let timeout = Timeout::new(upload_commit_timeout_ms(total_bytes), move || {
            link.send_message(SessionViewMsg::UploadCommitTimeout);
        });
        self.pending_upload_prompt = Some(PendingUploadPrompt {
            remaining,
            content,
            reasoning_effort,
            destination,
            _timeout: timeout,
        });
        false
    }

    /// Every file of an upload is on the agent host: send its prompt, or hand
    /// it back to the bar to add to the work queue.
    fn release_upload(
        &mut self,
        content: String,
        reasoning_effort: Option<ReasoningEffort>,
        destination: UploadDestination,
    ) {
        match destination {
            UploadDestination::Send => {
                self.dispatch_agent_input(
                    serde_json::Value::String(content),
                    None,
                    reasoning_effort,
                );
                self.notify_input_bar(InputBarInbound::UploadConfirmed);
            }
            UploadDestination::WorkQueue { item_id } => {
                self.notify_input_bar(InputBarInbound::QueueUpload { content, item_id });
            }
        }
    }

    /// A `FileUploadResult` arrived from the proxy (or was synthesized by
    /// the backend). Resolve the held prompt, or stash the result if the
    /// prompt handoff hasn't happened yet.
    fn handle_upload_result(&mut self, fields: shared::FileUploadResultFields) -> bool {
        if self
            .pending_secret_drop
            .as_ref()
            .is_some_and(|pending| pending.upload_id == fields.upload_id)
        {
            let Some(pending) = self.pending_secret_drop.take() else {
                return false;
            };
            if fields.success {
                if let Some(path) = fields.path {
                    let message = shared::PortalMessage::with_content(vec![
                        shared::PortalContent::SecretDrop {
                            path,
                            file_size: pending.file_size,
                        },
                    ]);
                    self.dispatch_agent_input(message.to_json(), None, pending.reasoning_effort);
                    self.notify_input_bar(InputBarInbound::UploadConfirmed);
                } else {
                    self.push_upload_error("secret-drop result did not include a path");
                }
            } else {
                self.push_upload_error(
                    &fields
                        .error
                        .unwrap_or_else(|| "secret upload failed".to_string()),
                );
            }
            return true;
        }
        if let Some(ref mut pending) = self.pending_upload_prompt {
            if pending.remaining.contains(&fields.upload_id) {
                if fields.success {
                    pending.remaining.remove(&fields.upload_id);
                    if pending.remaining.is_empty() {
                        if let Some(done) = self.pending_upload_prompt.take() {
                            self.release_upload(
                                done.content,
                                done.reasoning_effort,
                                done.destination,
                            );
                        }
                    }
                } else {
                    self.pending_upload_prompt = None;
                    let err = fields.error.unwrap_or_else(|| "upload failed".to_string());
                    self.push_upload_error(&err);
                }
                return true;
            }
        }
        // Pre-handoff (or unrelated) result: stash for handle_upload_prompt.
        if self.early_upload_results.len() < 64 {
            self.early_upload_results
                .insert(fields.upload_id.clone(), fields);
        }
        false
    }

    fn handle_secret_drop(
        &mut self,
        ctx: &Context<Self>,
        upload_id: String,
        file_size: u64,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> bool {
        let link = ctx.link().clone();
        let timeout = Timeout::new(45_000, move || {
            link.send_message(SessionViewMsg::UploadCommitTimeout);
        });
        self.pending_secret_drop = Some(PendingSecretDrop {
            upload_id: upload_id.clone(),
            file_size,
            reasoning_effort,
            _timeout: timeout,
        });
        if let Some(fields) = self.early_upload_results.remove(&upload_id) {
            return self.handle_upload_result(fields);
        }
        false
    }

    /// Surface a terminal upload failure in the transcript. The prompt
    /// referencing the file is deliberately NOT sent — the agent must never
    /// be told about a file that isn't fully on disk.
    fn push_upload_error(&mut self, err: &str) {
        self.messages.edit().push(RenderedMessage::local(
            shared::LocalFrame::error(format!(
                "File upload failed: {err}. Your message was not sent; it is back in the message box."
            )),
            None,
        ));
        self.notify_input_bar(InputBarInbound::UploadFailed);
    }

    fn notify_input_bar(&self, message: InputBarInbound) {
        if let Some(dispatcher) = &self.input_bar_dispatcher {
            dispatcher.emit(message);
        }
    }

    /// Hydrate the message buffer + task panel from a REST history batch.
    /// Each message is classified once via [`classify_output_msg_type`],
    /// task events are forwarded to the panel via [`derive_task_events`],
    /// and portal metadata stays in the typed sidecar carried by the API.
    fn handle_load_history(
        &mut self,
        ctx: &Context<Self>,
        mut messages: Vec<MessageData>,
        last_timestamp: Option<String>,
    ) {
        retain_newest_items_by_cost(&mut messages, MAX_MESSAGES_PER_SESSION, |message| {
            counts_toward_render_limit(&message.content)
        });
        let session_key = Self::session_key(ctx);
        self.dispatch_tasks(TasksInbound::ClearForReplay);
        self.claude_effort = Default::default();
        for msg in &messages {
            let tag = classify_output_msg_type(&msg.content);
            if let Ok(claude_msg) = serde_json::from_str::<shared::ClaudeOutput>(&msg.content) {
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
        *buffer = messages
            .into_iter()
            .map(|m| RenderedMessage::new(m.content, m.meta))
            .collect();
        deduplicate_secret_notices(buffer);
        self.last_message_timestamp = last_timestamp;
    }

    fn send_edit_stack_item(&mut self, item_id: Uuid) -> bool {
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

    fn drain_edit_stack_queue_if_idle(&mut self, ctx: &Context<Self>) {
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

    fn mark_edit_stack_item_sent(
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

    fn complete_edit_stack_item(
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

    fn dismiss_edit_stack_item(&mut self, ctx: &Context<Self>, item_id: Uuid) {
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

    /// Translate a plain-text submission from `InputBar` into an outbox-tracked
    /// `AgentInput`. The bar has already trimmed and cleared its textarea.
    fn send_text_input(
        &mut self,
        input: String,
        send_mode: SendMode,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        if input.is_empty() {
            return;
        }
        let send_mode = (send_mode != SendMode::Normal).then_some(send_mode);
        self.dispatch_agent_input(
            serde_json::Value::String(input),
            send_mode,
            reasoning_effort,
        );
    }

    /// Optimistically echo an `AgentInput`, record it in the outbox (assigning a
    /// fresh `client_msg_id`), and try to transmit. If the socket is down — or
    /// the send fails — the entry stays queued and is flushed on the next
    /// reconnect, so the input is never silently lost.
    fn dispatch_agent_input(
        &mut self,
        content: serde_json::Value,
        send_mode: Option<SendMode>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Uuid {
        let client_msg_id = Uuid::new_v4();
        if let Some(text) = content.as_str() {
            let now_iso = js_sys::Date::new_0()
                .to_iso_string()
                .as_string()
                .unwrap_or_default();
            self.pending_sends
                .push(optimistic_user_message(text, &now_iso, client_msg_id));
        }
        let frame = ClientToServer::AgentInput {
            content,
            send_mode,
            reasoning_effort,
            client_msg_id: Some(client_msg_id),
        };
        for dropped in self.outbox.record(client_msg_id, frame.clone()) {
            // Evicted from a full outbox — surface as failed rather than leave
            // it displaying as forever-pending.
            update_pending_send_delivery(
                &mut self.pending_sends,
                dropped,
                shared::InputDeliveryStage::Failed,
                Some("send backlog full"),
                false,
            );
        }
        self.transmit_input(client_msg_id, frame);
        client_msg_id
    }

    /// Hand a recorded frame to the transport, marking it transmitted on
    /// success. A failure (no socket / closing channel) leaves it queued for
    /// the reconnect flush.
    fn transmit_input(&mut self, client_msg_id: Uuid, frame: ClientToServer) {
        if let Some(sender) = self.ws_sender.clone() {
            if send_message(&sender, frame) {
                self.outbox.mark_transmitted(client_msg_id);
            }
        }
    }

    /// Resend every unresolved outbox frame on reconnect — including ones
    /// already handed to the old (now dead) transport, closing the
    /// in-flight-loss window. The backend dedupes by `client_msg_id` and
    /// re-acks anything it already handled (#1236), so this is at-least-once
    /// with idempotent delivery, never duplicate delivery.
    fn flush_outbox(&mut self) {
        let Some(sender) = self.ws_sender.clone() else {
            return;
        };
        for (client_msg_id, frame) in self.outbox.unresolved() {
            if send_message(&sender, frame) {
                self.outbox.mark_transmitted(client_msg_id);
            }
        }
    }

    fn observe_claude_effort(&mut self, content: &str, output: &shared::ClaudeOutput) {
        if matches!(output, shared::ClaudeOutput::System(_)) {
            let capability =
                serde_json::from_str::<shared::claude_effort::ClaudeEffortCapability>(content)
                    .unwrap_or_default();
            self.claude_effort.observe(output, capability);
        }
    }

    fn handle_received_output(&mut self, ctx: &Context<Self>, output: RenderedMessage) -> bool {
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
        if let Ok(claude_msg) = serde_json::from_str::<shared::ClaudeOutput>(output.content()) {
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
        super::helpers::clear_permission_checks(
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

        self.messages.edit().push(output);
        self.enforce_render_budget(ctx.props().session.agent_type);
        self.drain_edit_stack_queue_if_idle(ctx);
        true
    }

    /// Trim the live buffer to the budget for the current scroll state (see
    /// [`live_render_budget`]). Called again when tailing resumes, so the
    /// backlog deferred while scrolled back is dropped while the view is
    /// pinned to the bottom, where the eviction can't be seen.
    fn enforce_render_budget(&mut self, agent_type: shared::AgentType) {
        let budget = live_render_budget(self.should_autoscroll);
        let counts = |message: &RenderedMessage| message.counts_toward_render_limit(agent_type);
        // Only take the mutable path (which invalidates the cached grouping)
        // when something will actually be trimmed.
        if self.messages.iter().filter(|m| counts(m)).count() > budget {
            retain_newest_items_by_cost(self.messages.edit(), budget, counts);
        }
    }

    /// Agent-driven progress bars, pinned above the input bar so a long job's
    /// progress stays visible while the transcript scrolls. Reuses the upload
    /// bar's track/fill styling; a bar without a fraction is indeterminate.
    fn render_agent_progress(&self) -> Html {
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

    fn publish_live_status(&self) {
        if let Some(dispatcher) = &self.live_status_dispatcher {
            dispatcher.emit(self.live_status.clone());
        }
    }

    fn handle_ws_error(&mut self, ctx: &Context<Self>, err: String, retryable: bool) -> bool {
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

    fn attempt_reconnect(&self, ctx: &Context<Self>) {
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

    fn render_edit_stack_surface(&self, ctx: &Context<Self>, surface: SessionSurface) -> Html {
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

    fn render_edit_stack_panel(&self, ctx: &Context<Self>) -> Html {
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

    fn render_permission_handler(&self, ctx: &Context<Self>) -> Html {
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

    fn render_input_bar(&self, ctx: &Context<Self>) -> Html {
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

    fn render_tasks_panel(&self) -> Html {
        html! {
            <TasksPanel on_register={self.child_callbacks.tasks_register.clone()} />
        }
    }

    fn dispatch_tasks(&self, msg: TasksInbound) {
        if let Some(ref dispatcher) = self.tasks_dispatcher {
            dispatcher.emit(msg);
        }
    }
}

/// What [`SessionView::group_presentation`] was last computed from, and the result.
struct GroupingCache {
    revision: u64,
    agent_type: shared::AgentType,
    current_user_id: Option<String>,
    presentation: Rc<GroupPresentation>,
}

struct GroupPresentation {
    groups: Vec<Rc<MessageGroup>>,
    // The Nth terminator is paired with the Nth metric in the current list.
    // Cache positions so a metrics update can use the same group derivation.
    metric_indices: Vec<Option<usize>>,
}

impl SessionView {
    /// Reuse groups and their display metadata until the transcript, agent
    /// type or viewer changes.
    fn group_presentation(&self, ctx: &Context<Self>) -> Rc<GroupPresentation> {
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

/// Callbacks handed to `SessionView`'s child components, built once in
/// `create()`. A `Callback` compares by identity, so building these per
/// `view()` made every child's props unequal and re-rendered `InputBar`,
/// `PermissionHandler`, `TasksPanel`, `PluginSelector` and `ForwardChips` on
/// every session render.
struct ChildCallbacks {
    plugin_inventory_loaded: Callback<(Uuid, PluginInventoryResponse)>,
    toggle_plugins_panel: Callback<MouseEvent>,
    open_forward: Callback<ForwardInfo>,
    forwards_loaded: Callback<Vec<ForwardInfo>>,
    permission_register: Callback<Callback<PermissionUpdate>>,
    permission_pending_changed: Callback<bool>,
    permission_response: Callback<(String, PermissionResponseKind)>,
    refocus_input: Callback<()>,
    input_bar_register: Callback<Callback<InputBarInbound>>,
    send_text: Callback<(String, SendMode, Option<ReasoningEffort>)>,
    send_frame: Callback<ClientToServer>,
    queued: Callback<Vec<EditStackItem>>,
    upload_prompt: Callback<UploadPrompt>,
    secret_drop: Callback<(String, u64, Option<ReasoningEffort>)>,
    upload_error: Callback<String>,
    live_status_register: Callback<Callback<LiveStatusSnapshot>>,
    live_status_rendered: Callback<()>,
    tasks_register: Callback<Callback<TasksInbound>>,
}

impl ChildCallbacks {
    fn new(link: &yew::html::Scope<SessionView>) -> Self {
        Self {
            plugin_inventory_loaded: link.callback(SessionViewMsg::PluginInventoryLoaded),
            toggle_plugins_panel: link.callback(|_| SessionViewMsg::TogglePluginsPanel),
            open_forward: link.callback(SessionViewMsg::OpenForwardSurface),
            forwards_loaded: link.callback(SessionViewMsg::ForwardsLoaded),
            permission_register: link.callback(SessionViewMsg::PermissionDispatcherRegistered),
            permission_pending_changed: link.callback(SessionViewMsg::PermissionPendingChanged),
            permission_response: link
                .callback(|(rid, kind)| SessionViewMsg::PermissionAnswered(rid, kind)),
            refocus_input: link.callback(|_| SessionViewMsg::RefocusInput),
            input_bar_register: link.callback(SessionViewMsg::InputBarDispatcherRegistered),
            send_text: link.callback(|(text, mode, reasoning_effort)| {
                SessionViewMsg::SendText(text, mode, reasoning_effort)
            }),
            send_frame: link.callback(SessionViewMsg::SendFrame),
            queued: link.callback(SessionViewMsg::EditStackLoaded),
            upload_prompt: link.callback(SessionViewMsg::UploadPrompt),
            secret_drop: link.callback(|(upload_id, file_size, reasoning_effort)| {
                SessionViewMsg::SecretDrop {
                    upload_id,
                    file_size,
                    reasoning_effort,
                }
            }),
            upload_error: link.callback(SessionViewMsg::UploadError),
            live_status_register: link.callback(SessionViewMsg::LiveStatusRegistered),
            live_status_rendered: link.callback(|_| SessionViewMsg::LiveStatusRendered),
            tasks_register: link.callback(SessionViewMsg::TasksDispatcherRegistered),
        }
    }
}

fn same_reply_time(raw: &str, expected: &str) -> bool {
    let parse = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .map(|t| t.naive_utc())
            .ok()
            .or_else(|| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok())
    };
    parse(raw).zip(parse(expected)).is_some_and(|(a, b)| a == b)
}

#[cfg(test)]
mod signin_notice_tests {
    use super::relaunched_since;

    /// The note after a sign-in clears only when a later launch succeeded;
    /// the count is unchanged by a socket reconnect to the same process.
    #[test]
    fn only_a_later_launch_counts_as_a_restart() {
        assert!(!relaunched_since(3, 3));
        assert!(relaunched_since(3, 4));
    }
}

#[cfg(test)]
mod upload_timeout_tests {
    use super::upload_commit_timeout_ms;

    #[test]
    fn small_uploads_keep_the_base_wait() {
        assert_eq!(upload_commit_timeout_ms(0), 45_000);
        assert_eq!(upload_commit_timeout_ms(32 * 1024), 46_000);
    }

    #[test]
    fn large_uploads_get_time_to_arrive() {
        // The 9.7 MB spreadsheet that timed out at 45 s gets over five minutes.
        assert!(upload_commit_timeout_ms(9_739_727) > 5 * 60 * 1000);
    }

    #[test]
    fn the_wait_is_capped() {
        assert_eq!(upload_commit_timeout_ms(u64::MAX), 15 * 60 * 1000);
    }
}
