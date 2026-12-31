//! SessionView component - Main terminal view for a single session
//!
//! Residual orchestrator after the EPIC #809 decomposition: WebSocket
//! connect/reconnect, message-buffer rendering, awaiting-input gate, and
//! glue between the three sub-components (`PermissionHandler`, `TasksPanel`,
//! `InputBar`). Pure helpers (msg-type classification, metadata injection,
//! pending-send reconciliation, autoscroll-transition math) live in
//! `helpers/`; task-event derivation lives alongside its consumer in
//! `tasks_panel.rs`.
//!
//! This module holds the component's state and lifecycle. Message handling
//! lives in `update.rs`, rendering in `view.rs`, the socket in `ws.rs`, input
//! in `input.rs`, uploads in `uploads.rs` and the edit stack in
//! `edit_stack.rs`.

mod edit_stack;
mod input;
mod update;
mod uploads;
mod view;
mod ws;

use edit_stack::edit_stack_fetch;
use view::GroupingCache;

use super::item_previews::ItemPreviews;
use crate::components::renderers::message::CredentialPromptHost;
use crate::components::renderers::message::{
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
    advance_replay_watermark, deduplicate_secret_notices, insert_turn_metrics_sorted,
    live_render_budget, merge_replay_by_time, retain_newest_items_by_cost,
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

/// `(session, branch, pr_url, repo_url, pr_refs)` emitted when a session's git metadata changes.
pub type BranchChangeEvent = (
    SessionKey,
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<shared::PrRef>,
);

/// Props for the SessionView component
#[derive(Properties, PartialEq)]
pub struct SessionViewProps {
    pub session: SessionInfo,
    /// The portal hosting `session`; every session-scoped request and the
    /// session socket resolve against it, and descendants inherit it as the
    /// `PortalClient` context.
    pub portal: PortalClient,
    pub focused: bool,
    pub wake_revision: u32,
    pub history_revision: u32,
    #[prop_or_default]
    pub attention: Option<shared::api::SessionAttention>,
    pub on_connected_change: Callback<(SessionKey, bool)>,
    pub on_renamed: Callback<()>,
    pub on_branch_change: Callback<BranchChangeEvent>,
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

fn is_mobile_surface_viewport() -> bool {
    web_sys::window()
        .and_then(|window| window.inner_width().ok())
        .and_then(|value| value.as_f64())
        .is_some_and(|width| width < 700.0)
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
    /// The transcript box or its newest messages changed size without the
    /// user scrolling: the phone keyboard opened or closed, a hidden view
    /// was shown again, or a reply finished laying out after it rendered.
    /// Re-pin to the bottom if tailing; never stop tailing for it.
    TranscriptResized,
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
    history_pending: bool,
    messages: Transcript,
    /// Persisted rows already delivered, so a replay/live overlap renders once.
    persisted_rows: super::helpers::PersistedRows,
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
    /// Watches the transcript box and its newest messages for size changes
    /// that no Yew render of this component follows (see `TranscriptResized`).
    resize_observer: Option<web_sys::ResizeObserver>,
    #[allow(dead_code)]
    resize_callback: Option<Closure<dyn FnMut(js_sys::Array)>>,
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
    claude_signin_notice: Option<(u32, Timeout)>,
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

        Self::hydrate_and_connect(ctx, &socket_lifetime, None);

        Self {
            socket_lifetime,
            history_pending: false,
            messages: Transcript::default(),
            persisted_rows: Default::default(),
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
            resize_observer: None,
            resize_callback: None,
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
        let woke = ctx.props().wake_revision != old_props.wake_revision;
        if woke {
            self.socket_lifetime.close();
            self.socket_lifetime = SocketLifetime::default();
            self.reconnect_timer = None;
            self.reconnect_attempt = 0;
            self.ws_connected = false;
            self.ws_sender = None;
            ctx.props()
                .on_connected_change
                .emit((Self::session_key(ctx), false));
            self.history_pending |= ctx.props().history_revision != old_props.history_revision;
            if !self.history_pending {
                self.attempt_reconnect(ctx);
            }
        }
        if self.history_pending && ctx.props().focused {
            self.history_pending = false;
            Self::hydrate_and_connect(
                ctx,
                &self.socket_lifetime,
                self.last_message_timestamp.clone(),
            );
        }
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
            .as_ref()
            .is_some_and(|(at, _)| relaunched_since(*at, ctx.props().launch_count))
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
            // A receipt is valid once the transcript has caught up to the
            // completed response: it holds a durable row at or after the
            // reply's time, so a reader at the bottom has passed the reply.
            // Requiring that exact row made a long-open view that lost or
            // merged it never mark the reply read, so its pill stayed red.
            // Selecting a loading/hidden view is not reading it.
            let rendered = ctx
                .props()
                .attention
                .as_ref()
                .filter(|reply| {
                    reply.reply_at.as_deref().is_some_and(|at| {
                        self.messages
                            .iter()
                            .any(|m| m.raw_iso().is_some_and(|raw| reaches_reply(raw, at)))
                    })
                })
                .and_then(|reply| reply.reply_id);
            if let Some(id) = rendered {
                let _ = element.set_attribute("data-rendered-reply", &id.to_string());
            } else {
                let _ = element.remove_attribute("data-rendered-reply");
            }
            // Diagnostics for the read receipt, read from the browser console:
            // the reply time this view was given, the newest server time it
            // holds, and how many of its rows carry a server time.
            let reply_at = ctx
                .props()
                .attention
                .as_ref()
                .map_or("no attention row", |reply| {
                    reply.reply_at.as_deref().unwrap_or("no reply")
                });
            let timed: Vec<&str> = self.messages.iter().filter_map(|m| m.raw_iso()).collect();
            let _ = element.set_attribute("data-receipt-reply-at", reply_at);
            let _ = element.set_attribute(
                "data-receipt-newest-row",
                timed.last().copied().unwrap_or("none"),
            );
            let _ = element.set_attribute(
                "data-receipt-rows",
                &format!("{} of {}", timed.len(), self.messages.iter().count()),
            );

            if first_render {
                let element_clone = element.clone();
                let link = ctx.link().clone();
                // A scroll event also fires when the box itself changes height
                // (the phone keyboard opening shrinks it), which leaves the
                // view short of the bottom. That is not the user scrolling
                // back, so it must re-pin rather than stop tailing.
                let last_height = Rc::new(std::cell::Cell::new(element.client_height()));
                let closure = Closure::new(move || {
                    let scroll_top = element_clone.scroll_top();
                    let scroll_height = element_clone.scroll_height();
                    let client_height = element_clone.client_height();
                    if client_height != last_height.replace(client_height) {
                        link.send_message(SessionViewMsg::TranscriptResized);
                        return;
                    }
                    let at_bottom = scroll_height - scroll_top - client_height < 50;
                    link.send_message(SessionViewMsg::AutoscrollChanged(at_bottom));
                });

                let _ = element
                    .add_event_listener_with_callback("scroll", closure.as_ref().unchecked_ref());

                self.scroll_listener = Some(closure);

                let link = ctx.link().clone();
                let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |_entries| {
                    link.send_message(SessionViewMsg::TranscriptResized);
                });
                if let Ok(observer) =
                    web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref())
                {
                    observer.observe(&element);
                    self.resize_observer = Some(observer);
                    self.resize_callback = Some(callback);
                }
            }
            self.observe_newest_messages(&element);

            self.follow_transcript_tail(&element);
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        self.reduce(ctx, msg)
    }

    fn destroy(&mut self, _ctx: &Context<Self>) {
        self.socket_lifetime.close();
        if let Some(observer) = self.resize_observer.take() {
            observer.disconnect();
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        self.render(ctx)
    }
}

// Helper methods extracted from the main impl
impl SessionView {
    /// Watch the newest few messages, where a reply that is still laying out
    /// lives. `observe` is idempotent, so re-observing on each render is cheap;
    /// older messages have settled and are left alone.
    fn observe_newest_messages(&self, element: &Element) {
        const NEWEST: u32 = 3;
        let Some(observer) = &self.resize_observer else {
            return;
        };
        let children = element.children();
        let count = children.length();
        for index in count.saturating_sub(NEWEST)..count {
            if let Some(child) = children.item(index) {
                observer.observe(&child);
            }
        }
    }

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

/// Whether a transcript row at `raw` is at or after the reply at `expected`.
fn reaches_reply(raw: &str, expected: &str) -> bool {
    let parse = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .map(|t| t.naive_utc())
            .ok()
            .or_else(|| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok())
    };
    parse(raw).zip(parse(expected)).is_some_and(|(a, b)| a >= b)
}

#[cfg(test)]
mod reply_receipt_tests {
    use super::reaches_reply;

    #[test]
    fn the_reply_row_itself_or_any_later_row_reaches_the_reply() {
        let reply = "2026-12-31T20:04:58.526296+00:00";
        assert!(reaches_reply("2026-12-31T20:04:58.526296", reply));
        assert!(reaches_reply("2026-12-31T20:12:30.907082", reply));
        assert!(!reaches_reply("2026-12-31T20:04:58.526295", reply));
        assert!(!reaches_reply("not a time", reply));
    }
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
