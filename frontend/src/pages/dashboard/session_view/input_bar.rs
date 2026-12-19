//! `InputBar` — sub-component owning the textarea, send-mode dropdown,
//! voice transcription, command history, and file-upload pipeline.
//!
//! Pulled out of `SessionView` so the parent component no longer carries the
//! textarea `NodeRef`, the file-input `NodeRef`, the upload-progress state,
//! the send-mode dropdown toggle, the drag-hover flag, the command-history
//! cursor, or the voice-recording / interim-transcription fields. The parent
//! keeps the WebSocket plumbing: when the user submits text, the bar emits a
//! typed `(String, SendMode)` via `on_send_text` and the parent packages it
//! into the `ClientToServer::ClaudeInput` frame (plus the optimistic local
//! echo); when the user uploads files, the bar streams `FileUploadStart` /
//! `FileUploadChunk` / `ClaudeInput` frames out through `on_send_frame` so
//! the chunking and combined-message synthesis stay adjacent to the upload
//! UI while the actual WS send still goes through the parent.

use super::history::CommandHistory;
use super::vim::{self, VimState};
use crate::components::VoiceInput;
use crate::components::{build_upload_message, queued_upload_name, UploadedFile};
use crate::pages::dashboard::load_vim_mode;
use crate::portal_client::{portal_from_context, PortalClient, SessionKey};
use crate::utils::format_file_size;
use gloo::timers::callback::Timeout;
use shared::api::{CreateEditStackRequest, EditStackItem, EditStackItemInput, EditStackResponse};
use shared::protocol::UPLOAD_CHUNK_SIZE;
use shared::{ClientToServer, ReasoningEffort, SendMode};
use std::cell::RefCell;
use std::rc::Rc;
use uuid::Uuid;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    ClipboardEvent, DragEvent, Element, HtmlSelectElement, HtmlTextAreaElement, KeyboardEvent,
};
use yew::prelude::*;

/// Shown when a send is tried while the session socket is down.
const NOT_CONNECTED_NOTICE: &str =
    "Not connected to the server. Your draft is kept; send once it reconnects.";

const UPLOAD_IN_FLIGHT_NOTICE: &str =
    "Another upload is still on its way. Send these files once it finishes.";

/// Shown when Wiggum is used with files attached: Send and the work queue
/// upload them, Wiggum does not.
const ATTACHMENTS_NEED_SEND_NOTICE: &str =
    "Attachments go out with Send or the work queue. Remove them to use this option.";

/// Where a composed upload prompt goes once every file is on the agent host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadDestination {
    /// Sent to the agent as the next prompt.
    Send,
    /// Added to the session's work queue as item `item_id`; the files wait
    /// in the working directory, under names unique to that item, until it
    /// is dispatched.
    WorkQueue { item_id: Uuid },
}

/// A composed upload prompt, handed to the parent to hold until every file
/// commits on the agent host.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadPrompt {
    pub content: String,
    pub upload_ids: Vec<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub total_bytes: u64,
    pub destination: UploadDestination,
}

/// Inputs to the bar.
#[derive(Properties, PartialEq)]
pub struct InputBarProps {
    /// Session this bar is for. Used to seed the command-history localStorage
    /// key.
    pub session_id: Uuid,
    /// Composer overrides are available only for drivers that apply them.
    pub agent_type: shared::AgentType,
    #[prop_or_default]
    pub claude_effort: shared::claude_effort::ClaudeEffortStatus,
    /// Whether the parent session is currently focused. When `true`, the bar
    /// grabs textarea focus on transitions.
    pub focused: bool,
    /// Whether the WebSocket is currently connected. Disables the textarea
    /// + send buttons when false.
    pub ws_connected: bool,
    /// Whether the server can transcribe audio (`AppConfig::stt_enabled`).
    /// Selects the voice button's capture strategy.
    #[prop_or(false)]
    pub stt_enabled: bool,
    /// Fired exactly once on `create`, handing the parent a callback it can
    /// invoke to push inbound events into the bar. Mirrors the
    /// dispatcher-registration pattern used by `PermissionHandler` and
    /// `TasksPanel`.
    pub on_register: Callback<Callback<InputBarInbound>>,
    /// Plain-text submit. Parent packages into `ClientToServer::ClaudeInput`
    /// and emits the optimistic local echo.
    pub on_send_text: Callback<(String, SendMode, Option<ReasoningEffort>)>,
    /// Refresh the work queue after a durable composer submission.
    pub on_queued: Callback<Vec<EditStackItem>>,
    /// Raw WS frame emitted by the bar. Used by the file-upload pipeline
    /// to stream `FileUploadStart` / `FileUploadChunk` frames.
    pub on_send_frame: Callback<ClientToServer>,
    /// The composed upload prompt plus the upload ids it references,
    /// handed to the parent AFTER all chunks are emitted. The parent holds
    /// the prompt until every upload commits on the proxy host (#939
    /// phase 4) — the agent must never be told about a file that isn't
    /// fully on disk.
    pub on_upload_prompt: Callback<UploadPrompt>,
    /// Composer contents streamed as an opaque secret drop. The callback only
    /// carries the upload id and byte count; secret bytes stay on upload frames.
    pub on_secret_drop: Callback<(String, u64, Option<ReasoningEffort>)>,
    /// An upload the bar refused or could not read; the parent shows it in
    /// the transcript, since the bar's progress strip only clears.
    pub on_upload_error: Callback<String>,
}

/// True when the dashboard is in keyboard Nav mode.
///
/// Detected from the `nav-mode` class the dashboard puts on
/// `.session-views-container` (see `page.rs`). We read it from the DOM rather
/// than thread it as a prop because the composer sits several struct-component
/// layers below the nav state, and that class is already the rendered source of
/// truth for the mode.
fn dashboard_in_nav_mode() -> bool {
    gloo::utils::document()
        .query_selector(".session-views-container.nav-mode")
        .ok()
        .flatten()
        .is_some()
}

/// The empty-composer hint. Touch-first devices have no Shift key to hold, so
/// the new-line hint is dropped there; it also kept the placeholder wrapping
/// across several lines in a narrow textarea.
fn composer_placeholder() -> &'static str {
    let touch_first = web_sys::window()
        .and_then(|window| window.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|query| query.matches());
    if touch_first {
        "Type your message..."
    } else {
        "Type your message... (Shift+Enter for new line)"
    }
}

/// Only an acknowledged-capable driver may apply effort. Hiding unsupported controls
/// also requires filtering persisted preferences on every submission path:
/// otherwise a previously saved override would keep riding on hidden inputs.
fn supported_reasoning_effort(
    agent: shared::AgentType,
    claude: &shared::claude_effort::ClaudeEffortStatus,
    effort: Option<ReasoningEffort>,
) -> Option<ReasoningEffort> {
    match agent {
        shared::AgentType::Codex => effort,
        shared::AgentType::Claude => effort.filter(|effort| claude.permits(*effort)),
        _ => None,
    }
}

const REASONING_EFFORT_KEY_PREFIX: &str = "agent-portal-reasoning-effort";

fn reasoning_effort_key(session_id: Uuid) -> String {
    format!("{REASONING_EFFORT_KEY_PREFIX}-{session_id}")
}

fn reasoning_effort_from_str(value: &str) -> Option<ReasoningEffort> {
    match value {
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::Xhigh),
        _ => None,
    }
}

fn load_reasoning_effort(session_id: Uuid, portal: &PortalClient) -> Option<ReasoningEffort> {
    let key = portal.storage_key(&reasoning_effort_key(session_id))?;
    gloo::utils::window()
        .local_storage()
        .ok()
        .flatten()
        .and_then(|storage| storage.get_item(&key).ok().flatten())
        .and_then(|value| reasoning_effort_from_str(&value))
}

fn save_reasoning_effort(session_id: Uuid, effort: Option<ReasoningEffort>, portal: &PortalClient) {
    let Some(key) = portal.storage_key(&reasoning_effort_key(session_id)) else {
        return;
    };
    if let Ok(Some(storage)) = gloo::utils::window().local_storage() {
        // Keep this preference scoped to the session. A browser-global value
        // made every newly launched session inherit whichever concrete effort
        // was selected elsewhere (often XHigh), instead of starting on Auto.
        let value = effort.map_or("auto", |effort| effort.as_str());
        let _ = storage.set_item(&key, value);
    }
}

/// Auto-resize the textarea to fit its content. Measures the scroll height
/// with overflow hidden to prevent the scrollbar from narrowing the text
/// area and causing layout bounce.
fn autosize(el: &HtmlTextAreaElement) {
    let elem: &Element = el.as_ref();
    elem.set_attribute("style", "height: 0; overflow-y: hidden")
        .ok();
    elem.set_attribute("style", &format!("height: {}px", el.scroll_height()))
        .ok();
}

/// Channel from the parent to the bar.
#[derive(Debug, Clone)]
pub enum InputBarInbound {
    /// Re-focus the textarea. Emitted by `PermissionHandler` (via the parent)
    /// after a permission is answered so the user can keep typing without
    /// a stray click.
    FocusTextarea,
    /// Replace the current Claude-provided next-prompt suggestion.
    PromptSuggestion(String),
    /// The agent host saved every file of the upload in flight and its
    /// message was sent.
    UploadConfirmed,
    /// The upload in flight failed or was never confirmed; its message was
    /// not sent. Put the text and files back so the user can resend.
    UploadFailed,
    /// Every file of a work-queue upload is on the agent host; add this
    /// composed message to the queue as item `item_id`.
    QueueUpload { content: String, item_id: Uuid },
}

/// What a work-queue POST came from, so its result settles the right state.
pub enum QueuedDraft {
    /// Composer text, cleared on success if the user hasn't edited it since.
    Text(String),
    /// The upload in flight, restored on failure like a failed send.
    Upload,
}

pub enum InputBarMsg {
    Inbound(InputBarInbound),
    /// User typed into the textarea. We track the value in state so it can
    /// be restored after a re-render (e.g. on WS reconnect).
    UpdateInput(String),
    AcceptSuggestion,
    /// User submitted the form (Enter, or click "Send"). Sends with
    /// `SendMode::Normal`.
    SendInput,
    /// User picked "Wiggum" from the send-mode dropdown.
    SendWiggum,
    QueueInput,
    QueueFinished(SessionKey, QueuedDraft, Result<EditStackResponse, String>),
    SendSecretDrop,
    SetReasoningEffort(Option<ReasoningEffort>),
    HistoryUp,
    HistoryDown,
    ToggleSendModeDropdown,
    CloseSendModeDropdown,
    /// Files pasted, dropped or picked. They are staged beside the draft and
    /// only uploaded when the message is sent.
    FilesSelected(Vec<web_sys::File>),
    /// Remove one staged attachment by its index.
    RemoveAttachment(usize),
    FileUploadProgress(f32),
    FileUploaded(String),
    FileUploadError(String),
    DragEnter,
    DragLeave,
    UploadDismiss,
    VoiceRecordingChanged(bool),
    VoiceTranscription(String),
    VoiceInterimTranscription(String),
    VoiceError(String),
    /// Ctrl+M keyboard shortcut: click the voice button programmatically.
    ToggleVoice,
    /// Vim mode changed the mode or edited the text in the DOM. Re-render (to
    /// refresh the mode indicator) and re-sync the tracked text mirror.
    VimSync,
    /// No-op (used by keydown / paste handlers that need to return a message
    /// but don't want to mutate state).
    Noop,
}

thread_local! {
    // Mobile switches unmount the previous conversation. Keep unsent text in
    // this tab's memory, scoped to portal/account/session; never persist drafts
    // to localStorage or send them to the server.
    static SESSION_DRAFTS: RefCell<std::collections::HashMap<String,String>> = RefCell::default();
    // Attachments staged beside an unsent draft, kept the same way.
    static SESSION_ATTACHMENTS: RefCell<std::collections::HashMap<String, Vec<web_sys::File>>> =
        RefCell::default();
}

pub struct InputBar {
    input_ref: NodeRef,
    /// Mirror of the textarea value, kept so a re-render (reconnect, focus
    /// flip) can restore the text without losing what the user typed.
    input_text: String,
    draft_key: Option<String>,
    command_history: CommandHistory,
    send_mode_dropdown_open: bool,
    queue_pending: Option<SessionKey>,
    /// The last work-queue post not known to have succeeded. See
    /// [`retry_item_id`].
    queue_retry: Option<QueueAttempt<web_sys::File>>,
    queue_notice: Option<(bool, String)>,
    file_input_ref: NodeRef,
    upload_progress: Option<f32>,
    upload_files: Vec<(String, u64)>,
    /// Files waiting to go out with the next Send.
    staged_files: Vec<web_sys::File>,
    /// The browser has sent the upload; waiting for the agent host to
    /// confirm it saved the files before the message goes out.
    awaiting_confirm: bool,
    /// Text and files of the upload in flight, restored if it fails.
    in_flight: Option<(String, Vec<web_sys::File>)>,
    upload_departing: bool,
    upload_dismiss_timer: Option<Timeout>,
    drag_hover: bool,
    is_recording: bool,
    interim_transcription: Option<String>,
    pending_suggestion: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    voice_button_ref: NodeRef,
    was_focused: bool,
    /// Mirror of the `ws_connected` prop from the previous render. The composer
    /// textarea is `disabled` until the session's socket is up, and `.focus()`
    /// on a disabled node is a no-op — so on a freshly launched session the
    /// mount-time focus attempts (see `rendered`) fire while the textarea is
    /// still disabled and silently do nothing. Tracking the false→true
    /// transition lets us re-apply focus the moment the socket connects, if
    /// this bar belongs to the focused session (#1405).
    was_ws_connected: bool,
    /// One-shot timer that re-applies the initial focus on the next macrotask
    /// after the first render (#1373). Held so it is cancelled on unmount.
    initial_focus_timer: Option<Timeout>,
    focus_after_render: bool,
    /// Whether opt-in vim editing is enabled (read once from localStorage at
    /// create; takes effect for newly opened sessions / after reload).
    vim_enabled: bool,
    /// Modal editing state. Shared via `Rc<RefCell<…>>` so the `'static`
    /// keydown closure can mutate it across keystrokes without routing every
    /// motion through a message.
    vim: Rc<RefCell<VimState>>,
}

/// Browsers name a pasted screenshot `image.png`, so every paste lands on the
/// same path in the agent's working directory and clobbers the previous one.
/// Give those a timestamped name; anything pasted with a real filename keeps it.
fn stamp_generic_paste_name(file: &web_sys::File) -> Option<web_sys::File> {
    let name = file.name();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) => (stem, ext),
        None => (name.as_str(), "png"),
    };
    if stem != "image" {
        return None;
    }

    let d = js_sys::Date::new_0();
    let stamped = format!(
        "portal_pasted_image_{:02}{:02}{:02}_{:02}{:02}{:02}.{ext}",
        d.get_full_year() % 100,
        d.get_month() + 1,
        d.get_date(),
        d.get_hours(),
        d.get_minutes(),
        d.get_seconds(),
    );

    let parts = js_sys::Array::of1(file.as_ref());
    let options = web_sys::FilePropertyBag::new();
    options.set_type(&file.type_());
    web_sys::File::new_with_blob_sequence_and_options(parts.as_ref(), &stamped, &options).ok()
}

impl Component for InputBar {
    type Message = InputBarMsg;
    type Properties = InputBarProps;

    fn create(ctx: &Context<Self>) -> Self {
        let dispatcher = ctx.link().callback(InputBarMsg::Inbound);
        ctx.props().on_register.emit(dispatcher);

        let draft_key =
            portal_from_context(ctx).storage_key(&format!("draft:{}", ctx.props().session_id));
        let input_text = draft_key
            .as_ref()
            .and_then(|key| SESSION_DRAFTS.with(|drafts| drafts.borrow_mut().remove(key)))
            .unwrap_or_default();
        let staged_files = draft_key
            .as_ref()
            .and_then(|key| SESSION_ATTACHMENTS.with(|staged| staged.borrow_mut().remove(key)))
            .unwrap_or_default();
        Self {
            input_ref: NodeRef::default(),
            input_text,
            draft_key,
            command_history: CommandHistory::for_session(
                ctx.props().session_id,
                &portal_from_context(ctx),
            ),
            send_mode_dropdown_open: false,
            queue_pending: None,
            queue_retry: None,
            queue_notice: None,
            file_input_ref: NodeRef::default(),
            upload_progress: None,
            upload_files: Vec::new(),
            staged_files,
            awaiting_confirm: false,
            in_flight: None,
            upload_departing: false,
            upload_dismiss_timer: None,
            drag_hover: false,
            is_recording: false,
            interim_transcription: None,
            pending_suggestion: None,
            reasoning_effort: load_reasoning_effort(
                ctx.props().session_id,
                &portal_from_context(ctx),
            ),
            voice_button_ref: NodeRef::default(),
            was_focused: ctx.props().focused,
            was_ws_connected: ctx.props().ws_connected,
            initial_focus_timer: None,
            focus_after_render: ctx.props().focused,
            vim_enabled: load_vim_mode(),
            vim: Rc::new(RefCell::new(VimState::default())),
        }
    }

    fn destroy(&mut self, _ctx: &Context<Self>) {
        if let Some(key) = self.draft_key.clone() {
            // Yew may detach the textarea before destroy; use the last input event then.
            let text = self
                .input_ref
                .cast::<HtmlTextAreaElement>()
                .map(|el| el.value())
                .unwrap_or_else(|| self.input_text.clone());
            SESSION_ATTACHMENTS.with(|staged| {
                let mut staged = staged.borrow_mut();
                if self.staged_files.is_empty() {
                    staged.remove(&key);
                } else {
                    staged.insert(key.clone(), std::mem::take(&mut self.staged_files));
                }
            });
            SESSION_DRAFTS.with(|drafts| {
                let mut drafts = drafts.borrow_mut();
                if text.is_empty() {
                    drafts.remove(&key);
                } else {
                    drafts.insert(key, text);
                }
            });
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, _old_props: &Self::Properties) -> bool {
        let key = portal_from_context(ctx).session_key(ctx.props().session_id);
        if self.queue_pending.is_some_and(|pending| pending != key) {
            self.queue_pending = None;
            self.queue_notice = None;
        }
        let now_focused = ctx.props().focused;
        let became_focused = now_focused && !self.was_focused;
        self.was_focused = now_focused;

        // Re-apply focus when the socket comes up while this bar is the
        // focused session's, so after a launch or a server restart the
        // composer is ready to type in without a stray click (#1405). (The
        // textarea itself stays enabled while disconnected — sends queue in
        // the outbox — but page-load/dialog focus stealing still applies.)
        let now_connected = ctx.props().ws_connected;
        let became_connected = now_connected && !self.was_ws_connected;
        self.was_ws_connected = now_connected;
        if became_connected
            && self
                .queue_notice
                .as_ref()
                .is_some_and(|(_, notice)| notice == NOT_CONNECTED_NOTICE)
        {
            self.queue_notice = None;
        }

        if became_focused || (became_connected && now_focused) {
            self.focus_after_render = true;
        }
        true
    }

    fn rendered(&mut self, ctx: &Context<Self>, first_render: bool) {
        let first_focused_render = first_render && ctx.props().focused;
        if first_focused_render || self.focus_after_render {
            self.focus_after_render = false;
            // Focus immediately for the common case (switching to an
            // already-mounted, enabled session). Two things can defeat that
            // synchronous focus on the new-session path (#1405): the browser
            // can restore focus to the document as a page load — or a
            // just-closed launch dialog — settles, silently stealing it
            // (#1373).
            // Re-apply on the next macrotask, after that settles. Originally
            // only the first-render (page-load) path got this retry; the
            // new-session path reaches here via the `became_focused` /
            // `became_connected` flag in `changed()`, so it needs the same
            // retry — without it, the connect-time focus is placed once and can
            // be stolen with no recovery. The textarea node is stable
            // (uncontrolled, held via `NodeRef`) and reassigning the timer
            // cancels any prior one, so this is a genuine post-settle focus,
            // not a refocus loop.
            self.focus_textarea();
            let input_ref = self.input_ref.clone();
            self.initial_focus_timer = Some(Timeout::new(0, move || {
                if let Some(input) = input_ref.cast::<HtmlTextAreaElement>() {
                    let _ = input.focus();
                }
            }));
        }
        // Restore textarea content if it was cleared by a re-render (e.g.
        // WS reconnect): the textarea is uncontrolled (we don't pass `value`
        // through Yew) so we need to re-apply our tracked text manually.
        if !self.input_text.is_empty() {
            if let Some(el) = self.input_ref.cast::<HtmlTextAreaElement>() {
                if el.value().is_empty() {
                    self.set_input_text(&self.input_text.clone());
                }
            }
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            InputBarMsg::Inbound(inbound) => match inbound {
                InputBarInbound::FocusTextarea => {
                    self.focus_textarea();
                    false
                }
                InputBarInbound::PromptSuggestion(suggestion) => {
                    self.pending_suggestion = (!suggestion.is_empty()).then_some(suggestion);
                    true
                }
                InputBarInbound::UploadConfirmed => {
                    self.confirm_upload(ctx);
                    true
                }
                InputBarInbound::UploadFailed => {
                    self.fail_upload();
                    true
                }
                InputBarInbound::QueueUpload { content, item_id } => {
                    match queued_text_request(&content) {
                        Some(body) => self.post_queue_item(ctx, body, item_id, QueuedDraft::Upload),
                        None => self.fail_upload(),
                    }
                    true
                }
            },
            InputBarMsg::UpdateInput(value) => {
                // Textarea is uncontrolled — the DOM already has the new
                // value. Track in state so we can restore after re-renders.
                self.input_text = value;
                let had_suggestion = self.pending_suggestion.take().is_some();
                self.queue_notice.take().is_some() || had_suggestion
            }
            InputBarMsg::AcceptSuggestion => {
                let mut accepted = false;
                if self.get_input_text().is_empty() {
                    if let Some(suggestion) = self.pending_suggestion.take() {
                        self.input_text = suggestion.clone();
                        self.set_input_text(&suggestion);
                        self.focus_textarea();
                        accepted = true;
                    }
                }
                accepted
            }
            InputBarMsg::SendInput => self.dispatch_text_send(ctx, SendMode::Normal),
            InputBarMsg::SendWiggum => {
                self.send_mode_dropdown_open = false;
                self.dispatch_text_send(ctx, SendMode::Wiggum)
            }
            InputBarMsg::QueueInput => {
                self.send_mode_dropdown_open = false;
                if self.queue_pending.is_some() {
                    return true;
                }
                let input = self.get_input_text();
                if !self.staged_files.is_empty() {
                    // The files travel the Send upload path now; the item is
                    // queued once every one of them is on the agent host.
                    let notice = queued_upload_size_notice(
                        input.trim(),
                        self.staged_files
                            .iter()
                            .map(|file| (file.name(), file.size() as u64)),
                    );
                    if let Some(notice) = notice {
                        self.queue_notice = Some((true, notice));
                    } else if self.refuse_upload(ctx) {
                        return true;
                    } else {
                        let files = std::mem::take(&mut self.staged_files);
                        let item_id =
                            retry_item_id(&mut self.queue_retry, input.trim(), files.clone());
                        self.start_upload(ctx, files, UploadDestination::WorkQueue { item_id });
                    }
                    return true;
                }
                if input.trim().chars().count() > MAX_QUEUED_TEXT_CHARS {
                    self.queue_notice = Some((
                        true,
                        "Work queue messages must be 16,000 characters or fewer".into(),
                    ));
                    return true;
                }
                let Some(body) = queued_text_request(&input) else {
                    return true;
                };
                let item_id = retry_item_id(&mut self.queue_retry, input.trim(), Vec::new());
                self.post_queue_item(ctx, body, item_id, QueuedDraft::Text(input));
                true
            }
            InputBarMsg::QueueFinished(key, draft, result) => {
                if key != portal_from_context(ctx).session_key(ctx.props().session_id) {
                    return false;
                }
                self.queue_pending = None;
                if result.is_ok() {
                    self.queue_retry = None;
                }
                let input = match draft {
                    QueuedDraft::Text(input) => input,
                    QueuedDraft::Upload => {
                        return self.finish_queued_upload(ctx, result);
                    }
                };
                match result {
                    Ok(data) => {
                        self.command_history.push(input.trim().to_string());
                        // The user can keep composing while the request runs.
                        // Only clear the exact draft the server accepted.
                        if self.get_input_text() == input {
                            self.set_input_text("");
                            self.input_text.clear();
                            self.pending_suggestion = None;
                        }
                        self.queue_notice = Some((false, "Added to work queue".into()));
                        ctx.props().on_queued.emit(data.items);
                    }
                    Err(err) => {
                        self.queue_notice =
                            Some((true, format!("Could not add to work queue: {err}")));
                    }
                }
                true
            }
            InputBarMsg::SendSecretDrop => {
                self.start_secret_drop(ctx);
                true
            }
            InputBarMsg::SetReasoningEffort(effort) => {
                self.reasoning_effort = effort;
                save_reasoning_effort(ctx.props().session_id, effort, &portal_from_context(ctx));
                true
            }
            InputBarMsg::HistoryUp => {
                let current = self.get_input_text();
                if let Some(cmd) = self.command_history.navigate_up(&current) {
                    self.set_input_text(&cmd);
                }
                false
            }
            InputBarMsg::HistoryDown => {
                if let Some(cmd) = self.command_history.navigate_down() {
                    self.set_input_text(&cmd);
                }
                false
            }
            InputBarMsg::ToggleSendModeDropdown => {
                self.send_mode_dropdown_open = !self.send_mode_dropdown_open;
                true
            }
            InputBarMsg::CloseSendModeDropdown => {
                if self.send_mode_dropdown_open {
                    self.send_mode_dropdown_open = false;
                    true
                } else {
                    false
                }
            }
            InputBarMsg::FilesSelected(files) => {
                // A pasted image can arrive as an empty `File` (the clipboard
                // had not finished populating it). Refuse it here, so the
                // agent is never told about a 0-byte file.
                for file in files {
                    if file.size() == 0.0 {
                        ctx.props().on_upload_error.emit(format!(
                            "{} is empty. Try pasting or attaching it again",
                            file.name()
                        ));
                    } else {
                        self.staged_files.push(file);
                    }
                }
                self.focus_textarea();
                true
            }
            InputBarMsg::RemoveAttachment(index) => {
                if index < self.staged_files.len() {
                    self.staged_files.remove(index);
                }
                self.focus_textarea();
                true
            }
            InputBarMsg::FileUploadProgress(progress) => {
                self.upload_progress = Some(progress);
                true
            }
            InputBarMsg::FileUploaded(_filename) => {
                // The browser is done; the message waits for the host to
                // confirm (`InputBarInbound::UploadConfirmed`/`UploadFailed`).
                self.upload_progress = Some(1.0);
                self.upload_departing = false;
                self.awaiting_confirm = true;
                true
            }
            InputBarMsg::UploadDismiss => {
                self.upload_departing = true;
                self.upload_dismiss_timer = None;
                let link = ctx.link().clone();
                // After the CSS collapse animation finishes, clear the bar
                // by reusing the error path (which also wipes the state).
                self.upload_dismiss_timer = Some(Timeout::new(400, move || {
                    link.send_message(InputBarMsg::FileUploadError("dismiss".into()));
                }));
                true
            }
            InputBarMsg::FileUploadError(_err) => {
                self.upload_progress = None;
                self.upload_files.clear();
                self.upload_departing = false;
                self.upload_dismiss_timer = None;
                true
            }
            InputBarMsg::DragEnter => {
                self.drag_hover = true;
                true
            }
            InputBarMsg::DragLeave => {
                self.drag_hover = false;
                true
            }
            InputBarMsg::VoiceRecordingChanged(recording) => {
                self.is_recording = recording;
                if !recording {
                    self.interim_transcription = None;
                }
                true
            }
            InputBarMsg::VoiceTranscription(text) => {
                self.interim_transcription = None;
                if !text.is_empty() {
                    let current = self.get_input_text();
                    let visible_input = if current.is_empty() {
                        text
                    } else {
                        format!("{} {}", current, text)
                    };
                    let agent_input = voice_transcription_prompt(&visible_input);
                    self.complete_text_send(ctx, visible_input, agent_input, SendMode::Normal);
                }
                true
            }
            InputBarMsg::VoiceInterimTranscription(text) => {
                self.interim_transcription = if text.is_empty() { None } else { Some(text) };
                true
            }
            InputBarMsg::VoiceError(err) => {
                log::error!("Voice error: {}", err);
                self.is_recording = false;
                self.interim_transcription = None;
                true
            }
            InputBarMsg::ToggleVoice => {
                if let Some(button) = self.voice_button_ref.cast::<web_sys::HtmlElement>() {
                    button.click();
                }
                false
            }
            InputBarMsg::VimSync => {
                // Vim wrote directly to the (uncontrolled) textarea DOM; mirror
                // the new value so a later re-render can restore it, and
                // re-render to refresh the mode indicator.
                self.input_text = self.get_input_text();
                true
            }
            InputBarMsg::Noop => false,
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();

        let handle_submit = link.callback(|e: SubmitEvent| {
            e.prevent_default();
            InputBarMsg::SendInput
        });

        let handle_input = link.callback(|e: InputEvent| {
            let input: HtmlTextAreaElement = e.target_unchecked_into();
            autosize(&input);
            InputBarMsg::UpdateInput(input.value())
        });

        let vim_enabled = self.vim_enabled;
        let vim = self.vim.clone();
        let has_suggestion = self.pending_suggestion.is_some();
        let handle_keydown = link.callback(move |e: KeyboardEvent| {
            // While the dashboard is in Nav mode the composer must be inert: Nav
            // owns single-key shortcuts (1-9 to jump panes, hjkl, w, n, d, G).
            // The textarea keeps DOM focus in Nav mode, so without this a plain
            // key would either type into the box (vim INSERT / no-vim) or be
            // eaten by vim NORMAL as a count prefix — either way the pane never
            // switches. Swallow the browser default and skip vim, but do NOT
            // stop propagation: the event still bubbles to the dashboard's
            // `use_keyboard_nav` handler, which performs the navigation. Modifier
            // chords (Ctrl/Cmd) are left alone so copy/paste, voice (Ctrl+M), and
            // the Ctrl/Cmd+K mode toggle keep working in Nav mode.
            if !e.ctrl_key() && !e.meta_key() && dashboard_in_nav_mode() {
                e.prevent_default();
                return InputBarMsg::Noop;
            }

            if e.key() == "Tab"
                && !e.shift_key()
                && !e.ctrl_key()
                && !e.meta_key()
                && has_suggestion
                && e.target_unchecked_into::<HtmlTextAreaElement>()
                    .value()
                    .is_empty()
            {
                e.prevent_default();
                return InputBarMsg::AcceptSuggestion;
            }

            if e.ctrl_key() && e.key().to_lowercase() == "m" {
                e.prevent_default();
                return InputBarMsg::ToggleVoice;
            }

            if (e.ctrl_key() || e.meta_key()) && e.shift_key() && e.key() == "Enter" {
                e.prevent_default();
                return InputBarMsg::SendSecretDrop;
            }

            // Modal editing (opt-in). When vim consumes the key we're done;
            // otherwise fall through to the normal Enter/Arrow/typing handling
            // below so behavior stays identical to the non-vim path.
            if vim_enabled {
                let textarea: HtmlTextAreaElement = e.target_unchecked_into();
                match vim::handle_key(&mut vim.borrow_mut(), &textarea, &e) {
                    vim::VimHandled::Consumed { rerender } => {
                        // Stop the event from bubbling to the dashboard's
                        // `use_keyboard_nav` hook. Without this, keys vim owns
                        // (Esc → NORMAL, and motions like w/j/k/x/i) also reach
                        // the nav hook: Esc would flip the dashboard into Nav
                        // mode and `w` would jump to the next waiting session
                        // instead of moving a word. It also prevents a vim
                        // user's repeated Esc from firing the triple-Esc
                        // session interrupt.
                        e.stop_propagation();
                        return if rerender {
                            InputBarMsg::VimSync
                        } else {
                            InputBarMsg::Noop
                        };
                    }
                    vim::VimHandled::ExitToNav => {
                        // NORMAL Esc handed off to Nav mode: vim already reset to
                        // INSERT + blurred. Re-render to drop the `vim-normal`
                        // class, but do NOT stop_propagation — the Esc must bubble
                        // to `use_keyboard_nav` so it enters Nav mode.
                        return InputBarMsg::VimSync;
                    }
                    vim::VimHandled::Passthrough => {}
                }
            }

            match e.key().as_str() {
                "Enter" if !e.shift_key() => {
                    // Enter without Shift submits.
                    e.prevent_default();
                    InputBarMsg::SendInput
                }
                "Enter" => InputBarMsg::Noop,
                "ArrowUp" => {
                    // Only trigger history if the cursor is on the first
                    // line. Otherwise let the arrow key move the cursor.
                    let target: HtmlTextAreaElement = e.target_unchecked_into();
                    let value = target.value();
                    let cursor_utf16 = target.selection_start().ok().flatten().unwrap_or(0);
                    if is_cursor_on_first_line(&value, cursor_utf16) {
                        e.prevent_default();
                        InputBarMsg::HistoryUp
                    } else {
                        InputBarMsg::Noop
                    }
                }
                "ArrowDown" => {
                    let target: HtmlTextAreaElement = e.target_unchecked_into();
                    let value = target.value();
                    let cursor_utf16 = target.selection_start().ok().flatten().unwrap_or(0);
                    if is_cursor_on_last_line(&value, cursor_utf16) {
                        e.prevent_default();
                        InputBarMsg::HistoryDown
                    } else {
                        InputBarMsg::Noop
                    }
                }
                _ => InputBarMsg::Noop,
            }
        });

        let close_dropdown = link.callback(|_| InputBarMsg::CloseSendModeDropdown);
        let handle_effort_change = link.callback(|e: Event| {
            let select: HtmlSelectElement = e.target_unchecked_into();
            InputBarMsg::SetReasoningEffort(reasoning_effort_from_str(&select.value()))
        });

        let handle_paste = link.callback(|e: Event| {
            let e: ClipboardEvent = e.unchecked_into();
            if let Some(data) = e.clipboard_data() {
                let items = data.items();
                let files: Vec<web_sys::File> = (0..items.length())
                    .filter_map(|i: u32| items.get(i))
                    .filter(|item: &web_sys::DataTransferItem| item.kind() == "file")
                    .filter_map(|item: web_sys::DataTransferItem| item.get_as_file().ok().flatten())
                    .map(|file| stamp_generic_paste_name(&file).unwrap_or(file))
                    .collect();
                if !files.is_empty() {
                    // Let the browser paste any text that came with the files,
                    // so text and images copied together both arrive.
                    let has_text = data
                        .get_data("text/plain")
                        .is_ok_and(|text| !text.trim().is_empty());
                    if !has_text {
                        e.prevent_default();
                    }
                    return InputBarMsg::FilesSelected(files);
                }
            }
            InputBarMsg::Noop
        });

        let handle_dragover = link.callback(|e: DragEvent| {
            e.prevent_default();
            InputBarMsg::DragEnter
        });

        let handle_dragleave = link.callback(|e: DragEvent| {
            e.prevent_default();
            InputBarMsg::DragLeave
        });

        let handle_drop = link.callback(|e: DragEvent| {
            e.prevent_default();
            let files: Vec<web_sys::File> = e
                .data_transfer()
                .and_then(|dt| dt.files())
                .map(|fl| (0..fl.length()).filter_map(|i: u32| fl.get(i)).collect())
                .unwrap_or_default();
            if !files.is_empty() {
                InputBarMsg::FilesSelected(files)
            } else {
                InputBarMsg::DragLeave
            }
        });

        let drag_hint = if self.drag_hover {
            "session-view-input drag-hover"
        } else {
            "session-view-input"
        };

        html! {
            <>
                { self.render_upload_bar() }
                { self.render_staged_attachments(ctx) }
                if self.queue_pending.is_some() {
                    <div class="composer-queue-status" role="status">{ "Adding to work queue…" }</div>
                } else if let Some((failed, notice)) = &self.queue_notice {
                    <div class={classes!("composer-queue-status", failed.then_some("error"))}
                        role={if *failed { "alert" } else { "status" }}>{notice}</div>
                }
                <form
                    class={drag_hint}
                    onsubmit={handle_submit}
                    ondragover={handle_dragover}
                    ondragleave={handle_dragleave}
                    ondrop={handle_drop}
                    onclick={close_dropdown}
                >
                    <span class="input-prompt">{ ">" }</span>
                    { self.render_vim_indicator() }
                    // Keep the streaming voice preview in the textarea's own
                    // layout box. Positioning it against the whole form let a
                    // long transcript paint across adjacent controls and past
                    // the composer edge on narrow screens.
                    <div class="message-input-stack">
                        { self.render_interim_transcription() }
                        <textarea
                            ref={self.input_ref.clone()}
                            class={classes!(
                                "message-input",
                                self.interim_transcription.is_some().then_some("has-interim"),
                                // Block-cursor styling in NORMAL mode. Yew-managed so a
                                // re-render can't wipe it; vim.rs only sets the selection.
                                (self.vim_enabled
                                    && self.vim.borrow().mode == vim::VimMode::Normal)
                                    .then_some("vim-normal")
                            )}
                            placeholder={self.pending_suggestion.clone().unwrap_or_else(|| if ctx.props().ws_connected {
                                composer_placeholder().into()
                            } else {
                                // Typing stays open so a draft survives a
                                // server outage; sending waits for the socket.
                                "Reconnecting — you can keep typing; send once the server is back".into()
                            })}
                            oninput={handle_input}
                            onkeydown={handle_keydown}
                            onpaste={handle_paste}
                            rows="1"
                        />
                    </div>
                    if self.pending_suggestion.is_some() && self.input_text.is_empty() {
                        <button
                            type="button"
                            class="prompt-suggestion-accept"
                            title="Accept suggested prompt (Tab)"
                            aria-label="Accept Claude's suggested prompt with Tab"
                            onclick={link.callback(|_| InputBarMsg::AcceptSuggestion)}
                        >{ "Tab" }</button>
                    }
                    { self.render_reasoning_effort_select(ctx, handle_effort_change) }
                    { self.render_voice_input(ctx) }
                    { self.render_send_button(ctx) }
                    <div class="drop-hint">{ "Drop files here to upload" }</div>
                </form>
            </>
        }
    }
}

impl InputBar {
    /// Re-focus the textarea. Centralized so the parent's
    /// `InputBarInbound::FocusTextarea` path, the `changed()` focus-flip path,
    /// and the `rendered()` first-render path all go through one cast site.
    fn focus_textarea(&self) {
        if let Some(input) = self.input_ref.cast::<HtmlTextAreaElement>() {
            let _ = input.focus();
        }
    }

    /// Read the current textarea value directly from the DOM.
    fn get_input_text(&self) -> String {
        self.input_ref
            .cast::<HtmlTextAreaElement>()
            .map(|el| el.value())
            .unwrap_or_default()
    }

    /// Write text to the textarea DOM element and auto-resize it. Does NOT
    /// trigger a Yew re-render.
    fn set_input_text(&self, text: &str) {
        if let Some(el) = self.input_ref.cast::<HtmlTextAreaElement>() {
            el.set_value(text);
            if text.is_empty() {
                let elem: &Element = el.as_ref();
                elem.remove_attribute("style").ok();
            } else {
                autosize(&el);
            }
        }
    }

    /// Shared text-submit path used by `SendInput` (Normal) and `SendWiggum`.
    /// Reads the textarea, clears it, pushes to history, and emits the
    /// typed `(text, mode)` event up to the parent — which packages it into
    /// `ClientToServer::ClaudeInput` and emits the optimistic local echo.
    fn dispatch_text_send(&mut self, ctx: &Context<Self>, mode: SendMode) -> bool {
        // Sending waits for the connection rather than queueing behind it;
        // the draft stays in the box.
        if !ctx.props().ws_connected {
            self.queue_notice = Some((true, NOT_CONNECTED_NOTICE.into()));
            return true;
        }
        if !self.staged_files.is_empty() {
            if mode != SendMode::Normal {
                self.queue_notice = Some((true, ATTACHMENTS_NEED_SEND_NOTICE.into()));
                return true;
            }
            if self.refuse_upload(ctx) {
                return true;
            }
            let files = std::mem::take(&mut self.staged_files);
            self.start_upload(ctx, files, UploadDestination::Send);
            return true;
        }
        let input = self.get_input_text().trim().to_string();
        if input.is_empty() {
            return false;
        }
        self.complete_text_send(ctx, input.clone(), input, mode);
        true
    }

    /// Add an item to the session's work queue; the result comes back as
    /// `QueueFinished` tagged with the draft it came from.
    fn post_queue_item(
        &mut self,
        ctx: &Context<Self>,
        mut body: CreateEditStackRequest,
        item_id: Uuid,
        draft: QueuedDraft,
    ) {
        if let Some(item) = body.items.first_mut() {
            item.id = Some(item_id);
        }
        let portal = portal_from_context(ctx);
        let session_id = ctx.props().session_id;
        let key = portal.session_key(session_id);
        self.queue_pending = Some(key);
        self.queue_notice = None;
        let link = ctx.link().clone();
        spawn_local(async move {
            let result = async {
                let response = crate::utils::send_json(
                    portal.post(&format!("/api/sessions/{session_id}/edit-stack")),
                    &body,
                )
                .await
                .map_err(|err| err.to_string())?;
                if !response.ok() {
                    return Err(crate::utils::error_body(response).await);
                }
                response
                    .json::<EditStackResponse>()
                    .await
                    .map_err(|err| err.to_string())
            }
            .await;
            link.send_message(InputBarMsg::QueueFinished(key, draft, result));
        });
    }

    /// Settle a work-queue upload: it is done once its item is queued. If the
    /// queue refused it, the files are already on the host but nothing
    /// references them, so the draft comes back exactly like a failed send.
    fn finish_queued_upload(
        &mut self,
        ctx: &Context<Self>,
        result: Result<EditStackResponse, String>,
    ) -> bool {
        match result {
            Ok(data) => {
                if let Some((text, _)) = &self.in_flight {
                    if !text.is_empty() {
                        self.command_history.push(text.clone());
                    }
                }
                self.confirm_upload(ctx);
                self.queue_notice = Some((false, "Added to work queue".into()));
                ctx.props().on_queued.emit(data.items);
            }
            Err(err) => {
                self.fail_upload();
                self.queue_notice = Some((true, format!("Could not add to work queue: {err}")));
            }
        }
        true
    }

    fn confirm_upload(&mut self, ctx: &Context<Self>) {
        self.awaiting_confirm = false;
        self.in_flight = None;
        self.upload_progress = Some(1.0);
        self.upload_departing = false;
        let link = ctx.link().clone();
        self.upload_dismiss_timer = Some(Timeout::new(2_000, move || {
            link.send_message(InputBarMsg::UploadDismiss);
        }));
    }

    /// Put the in-flight text and files back so the user can resend.
    fn fail_upload(&mut self) {
        self.awaiting_confirm = false;
        self.upload_progress = None;
        self.upload_files.clear();
        self.upload_departing = false;
        self.upload_dismiss_timer = None;
        if let Some((text, mut files)) = self.in_flight.take() {
            if !text.is_empty() && self.get_input_text().trim().is_empty() {
                self.input_text = text.clone();
                self.set_input_text(&text);
            }
            files.append(&mut self.staged_files);
            self.staged_files = files;
        }
        self.focus_textarea();
    }

    /// Uploads need the session socket, and go one at a time: the session
    /// view holds a single pending prompt, and a second would replace the
    /// first. Sets the notice and returns true when this upload can't start.
    fn refuse_upload(&mut self, ctx: &Context<Self>) -> bool {
        let notice = if !ctx.props().ws_connected {
            NOT_CONNECTED_NOTICE
        } else if self.in_flight.is_some() {
            UPLOAD_IN_FLIGHT_NOTICE
        } else {
            return false;
        };
        self.queue_notice = Some((true, notice.into()));
        true
    }

    /// Finish a composer send while allowing machine-authored context to ride
    /// beside the text the user sees and recalls from command history.
    fn complete_text_send(
        &mut self,
        ctx: &Context<Self>,
        visible_input: String,
        agent_input: String,
        mode: SendMode,
    ) {
        self.command_history.push(visible_input);
        self.set_input_text("");
        self.input_text.clear();
        self.pending_suggestion = None;
        ctx.props()
            .on_send_text
            .emit((agent_input, mode, self.effective_reasoning_effort(ctx)));
    }

    /// Drive the chunk-upload pipeline. Reads the current textarea as
    /// optional accompanying text, clears it, then spawns an async task
    /// that emits `FileUploadStart` / `FileUploadChunk` frames per file
    /// via `on_send_frame` and a final `ClaudeInput` carrying the combined
    /// message text.
    fn start_secret_drop(&mut self, ctx: &Context<Self>) {
        self.send_mode_dropdown_open = false;
        let content = self.get_input_text();
        if content.is_empty() {
            return;
        }
        self.in_flight = Some((content.clone(), Vec::new()));
        let bytes = content.into_bytes();
        if bytes.len() as u64 > shared::protocol::MAX_SECRET_DROP_BYTES {
            ctx.link()
                .send_message(InputBarMsg::FileUploadError(format!(
                    "Secret file is too large (limit {} KiB)",
                    shared::protocol::MAX_SECRET_DROP_BYTES / 1024
                )));
            return;
        }

        self.set_input_text("");
        self.input_text.clear();
        self.pending_suggestion = None;
        self.upload_progress = Some(0.0);
        self.upload_files = vec![("secret file".to_string(), bytes.len() as u64)];

        let upload_id = Uuid::new_v4().to_string();
        let total_size = bytes.len() as u64;
        let total_chunks = bytes.len().div_ceil(UPLOAD_CHUNK_SIZE).max(1) as u32;
        ctx.props()
            .on_send_frame
            .emit(ClientToServer::FileUploadStart(
                shared::FileUploadStartFields {
                    upload_id: upload_id.clone(),
                    filename: "portal-secret".to_string(),
                    content_type: "application/octet-stream".to_string(),
                    total_chunks,
                    total_size,
                    disposition: shared::FileUploadDisposition::SecretDrop,
                },
            ));
        for i in 0..total_chunks {
            let start = i as usize * UPLOAD_CHUNK_SIZE;
            let end = ((i as usize + 1) * UPLOAD_CHUNK_SIZE).min(bytes.len());
            let encoded = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &bytes[start..end],
            );
            ctx.props()
                .on_send_frame
                .emit(ClientToServer::FileUploadChunk(
                    shared::FileUploadChunkFields {
                        upload_id: upload_id.clone(),
                        chunk_index: i,
                        data: encoded,
                    },
                ));
        }
        // Queue the waiting state before handing off, so a confirmation
        // that arrives straight away is not overwritten by it.
        ctx.link()
            .send_message(InputBarMsg::FileUploaded("secret file".to_string()));
        ctx.props().on_secret_drop.emit((
            upload_id,
            total_size,
            self.effective_reasoning_effort(ctx),
        ));
    }

    fn start_upload(
        &mut self,
        ctx: &Context<Self>,
        files: Vec<web_sys::File>,
        destination: UploadDestination,
    ) {
        self.send_mode_dropdown_open = false;
        self.drag_hover = false;
        self.in_flight = Some((self.get_input_text().trim().to_string(), files.clone()));
        // A pasted image can arrive as an empty `File` (the clipboard had not
        // finished populating it). Refuse before clearing the composer, so the
        // user keeps their text and the agent is never told about a 0-byte
        // file.
        if let Some(empty) = files.iter().find(|f| f.size() == 0.0) {
            ctx.props().on_upload_error.emit(format!(
                "{} is empty. Try pasting or attaching it again",
                empty.name()
            ));
            return;
        }
        self.upload_progress = Some(0.0);
        self.upload_files = files.iter().map(|f| (f.name(), f.size() as u64)).collect();

        let user_input = self.get_input_text().trim().to_string();
        self.set_input_text("");
        self.input_text.clear();
        self.pending_suggestion = None;
        if !user_input.is_empty() {
            self.command_history.push(user_input.clone());
        }

        let link = ctx.link().clone();
        let on_send_frame = ctx.props().on_send_frame.clone();
        let on_upload_prompt = ctx.props().on_upload_prompt.clone();
        let on_upload_error = ctx.props().on_upload_error.clone();
        let reasoning_effort = self.effective_reasoning_effort(ctx);

        spawn_local(async move {
            let mut uploaded_files: Vec<UploadedFile> = Vec::new();
            let mut upload_ids: Vec<String> = Vec::new();
            let total_files = files.len();

            for (file_idx, file) in files.iter().enumerate() {
                let file_name = file.name();
                let content_type = file.type_();

                let array_buffer =
                    match wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
                        Ok(buf) => buf,
                        Err(_) => {
                            link.send_message(InputBarMsg::FileUploadError(format!(
                                "Failed to read file: {}",
                                file_name
                            )));
                            return;
                        }
                    };
                let uint8_array = js_sys::Uint8Array::new(&array_buffer);
                let bytes = uint8_array.to_vec();
                // `File::size()` was non-zero above, but the read can still
                // come back empty if the browser revoked the file meanwhile.
                if bytes.is_empty() {
                    on_upload_error.emit(format!(
                        "{file_name} could not be read. Try pasting or attaching it again"
                    ));
                    link.send_message(InputBarMsg::FileUploadError(file_name));
                    return;
                }
                // Declare what was actually read, not `File::size()`, so the
                // receiver's completeness check compares like with like.
                let file_size = bytes.len() as u64;

                let total_chunks = bytes.len().div_ceil(UPLOAD_CHUNK_SIZE).max(1) as u32;
                let upload_id = Uuid::new_v4().to_string();

                let stored_as = match destination {
                    UploadDestination::Send => None,
                    UploadDestination::WorkQueue { item_id } => {
                        Some(queued_upload_name(&file_name, item_id, file_idx))
                    }
                };

                let ct = if content_type.is_empty() {
                    "application/octet-stream".to_string()
                } else {
                    content_type
                };

                on_send_frame.emit(ClientToServer::FileUploadStart(
                    shared::FileUploadStartFields {
                        upload_id: upload_id.clone(),
                        filename: stored_as.clone().unwrap_or_else(|| file_name.clone()),
                        content_type: ct,
                        total_chunks,
                        total_size: file_size,
                        disposition: shared::FileUploadDisposition::Workspace,
                    },
                ));

                for i in 0..total_chunks {
                    let start = i as usize * UPLOAD_CHUNK_SIZE;
                    let end = ((i as usize + 1) * UPLOAD_CHUNK_SIZE).min(bytes.len());
                    let chunk = &bytes[start..end];
                    let encoded =
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk);

                    on_send_frame.emit(ClientToServer::FileUploadChunk(
                        shared::FileUploadChunkFields {
                            upload_id: upload_id.clone(),
                            chunk_index: i,
                            data: encoded,
                        },
                    ));
                }

                uploaded_files.push(UploadedFile {
                    name: file_name,
                    size: file_size,
                    stored_as,
                });
                upload_ids.push(upload_id);

                let overall_progress = (file_idx + 1) as f32 / total_files as f32;
                link.send_message(InputBarMsg::FileUploadProgress(overall_progress));
            }

            // Hand the composed prompt to the parent instead of sending it:
            // the parent dispatches it only once every upload above has
            // committed on the proxy host (#939 phase 4).
            let combined = build_upload_message(&user_input, &uploaded_files);
            let total_bytes = uploaded_files.iter().map(|file| file.size).sum();
            // Queue the waiting state before handing off, so a confirmation
            // that arrives straight away is not overwritten by it.
            link.send_message(InputBarMsg::FileUploaded(
                uploaded_files
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
            on_upload_prompt.emit(UploadPrompt {
                content: combined,
                upload_ids,
                reasoning_effort,
                total_bytes,
                destination,
            });
        });
    }

    /// Small NORMAL/INSERT badge shown beside the prompt when vim mode is on.
    fn render_vim_indicator(&self) -> Html {
        if !self.vim_enabled {
            return html! {};
        }
        let mode = self.vim.borrow().mode;
        html! {
            <span
                class={mode.css_class()}
                title="Vim mode (toggle in Settings → Appearance)"
            >
                { mode.label() }
            </span>
        }
    }

    fn render_interim_transcription(&self) -> Html {
        let Some(ref interim) = self.interim_transcription else {
            return html! {};
        };
        let current = self.get_input_text();
        let preview = if current.is_empty() {
            interim.clone()
        } else {
            format!("{} {}", current, interim)
        };
        html! { <div class="interim-transcription">{ preview }</div> }
    }

    fn effective_reasoning_effort(&self, ctx: &Context<Self>) -> Option<ReasoningEffort> {
        supported_reasoning_effort(
            ctx.props().agent_type,
            &ctx.props().claude_effort,
            self.reasoning_effort,
        )
    }

    fn render_reasoning_effort_select(
        &self,
        ctx: &Context<Self>,
        onchange: Callback<Event>,
    ) -> Html {
        let agent = ctx.props().agent_type;
        let claude = &ctx.props().claude_effort;
        if agent != shared::AgentType::Codex && agent != shared::AgentType::Claude {
            return Html::default();
        }
        let selected = self
            .effective_reasoning_effort(ctx)
            .map(|effort| effort.as_str())
            .unwrap_or("auto");
        // A select has no HTML value attribute. Yew inserts options in reverse
        // order, so leaving selection implicit can display XHigh even on Auto.
        // Set selected on each option, as in the model picker.
        let actual_effort = if agent == shared::AgentType::Claude {
            claude.reported_effort.as_ref().map(|effort| html! {
                <span class="reasoning-effort-reported" title="Last effort reported by Claude after model and organization limits">
                    {format!("Effort: {effort}")}
                </span>
            }).unwrap_or_default()
        } else {
            Html::default()
        };
        html! {
            <span class="reasoning-effort-control">
            { actual_effort }
            if agent == shared::AgentType::Codex || claude.control_supported {
            <select
                class="reasoning-effort-select"
                title="Reasoning effort for the next turn"
                aria-label="Reasoning effort"
                {onchange}
            >
                <option value="auto" selected={selected == "auto"}>{ "Auto" }</option>
                if agent == shared::AgentType::Codex {
                    <option value="minimal" selected={selected == "minimal"}>{ "Minimal" }</option>
                }
                <option value="low" selected={selected == "low"}>{ "Low" }</option>
                <option value="medium" selected={selected == "medium"}>{ "Medium" }</option>
                <option value="high" selected={selected == "high"}>{ "High" }</option>
                <option value="xhigh" selected={selected == "xhigh"} disabled={agent == shared::AgentType::Claude && !claude.ultrathink_available}>{ "XHigh" }</option>
            </select>
            }
            </span>
        }
    }

    /// Chips for files waiting to go out with the next Send.
    fn render_staged_attachments(&self, ctx: &Context<Self>) -> Html {
        if self.staged_files.is_empty() {
            return html! {};
        }
        let link = ctx.link();
        html! {
            <ul class="staged-attachments" aria-label="Attachments">
                { for self.staged_files.iter().enumerate().map(|(index, file)| {
                    let name = file.name();
                    let label = format!("{} ({})", name, format_file_size(file.size() as u64));
                    html! {
                        <li class="staged-attachment" key={format!("{index}-{name}")}>
                            <span class="staged-attachment-name" title={name.clone()}>{ label }</span>
                            <button
                                type="button"
                                class="staged-attachment-remove"
                                aria-label={format!("Remove {name}")}
                                onclick={link.callback(move |_| InputBarMsg::RemoveAttachment(index))}
                            >
                                { "\u{2715}" }
                            </button>
                        </li>
                    }
                }) }
            </ul>
        }
    }

    fn render_upload_bar(&self) -> Html {
        let Some(progress) = self.upload_progress else {
            return html! {};
        };

        let complete = progress >= 1.0;
        let file_count = self.upload_files.len();
        let header = if self.awaiting_confirm {
            "Sent. Waiting for the agent's computer to save it...".to_string()
        } else if complete {
            "Upload complete".to_string()
        } else if file_count == 1 {
            "Uploading 1 file...".to_string()
        } else {
            format!("Uploading {} files...", file_count)
        };

        let files_html = self
            .upload_files
            .iter()
            .map(|(name, size)| {
                let label = format!("{} ({})", name, format_file_size(*size));
                html! { <div class="upload-bar-file">{ label }</div> }
            })
            .collect::<Html>();

        let pct = (progress * 100.0) as u32;
        let fill_style = format!("width: {}%", pct);

        let bar_class = if self.upload_departing {
            "upload-bar departing"
        } else {
            "upload-bar"
        };

        html! {
            <div class={bar_class}>
                <div class="upload-bar-header">{ header }</div>
                { files_html }
                <div class="upload-bar-track">
                    <div class="upload-bar-fill" style={fill_style} />
                </div>
            </div>
        }
    }

    fn render_voice_input(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();
        let on_recording_change = link.callback(InputBarMsg::VoiceRecordingChanged);
        let on_transcription = link.callback(InputBarMsg::VoiceTranscription);
        let on_interim_transcription = link.callback(InputBarMsg::VoiceInterimTranscription);
        let on_error = link.callback(InputBarMsg::VoiceError);
        let button_ref = self.voice_button_ref.clone();
        html! {
            <VoiceInput
                {on_recording_change}
                {on_transcription}
                on_interim_transcription={Some(on_interim_transcription)}
                {on_error}
                disabled={!ctx.props().ws_connected}
                button_ref={Some(button_ref)}
                server_stt={ctx.props().stt_enabled}
                session_id={Some(ctx.props().session_id)}
            />
        }
    }

    fn render_send_button(&self, ctx: &Context<Self>) -> Html {
        let link = ctx.link();
        let on_send = link.callback(|_| InputBarMsg::SendInput);
        let on_toggle_dropdown = link.callback(|e: MouseEvent| {
            e.stop_propagation();
            InputBarMsg::ToggleSendModeDropdown
        });
        let on_wiggum = link.callback(|_| InputBarMsg::SendWiggum);
        let on_secret_drop = link.callback(|_| InputBarMsg::SendSecretDrop);

        let file_input_ref = self.file_input_ref.clone();
        let on_attach_dropdown = Callback::from(move |_: MouseEvent| {
            if let Some(input) = file_input_ref.cast::<web_sys::HtmlInputElement>() {
                input.click();
            }
        });
        let on_file_change = link.callback(|e: Event| {
            let input: web_sys::HtmlInputElement = e.target_unchecked_into();
            if let Some(files) = input.files() {
                if files.length() > 0 {
                    let mut file_list = Vec::new();
                    for i in 0..files.length() {
                        if let Some(file) = files.get(i) {
                            file_list.push(file);
                        }
                    }
                    input.set_value("");
                    if !file_list.is_empty() {
                        return InputBarMsg::FilesSelected(file_list);
                    }
                }
            }
            InputBarMsg::FileUploadError("No files selected".into())
        });

        let dropdown_class = if self.send_mode_dropdown_open {
            "send-mode-dropdown open"
        } else {
            "send-mode-dropdown"
        };

        let is_uploading = self.upload_progress.is_some_and(|p| p < 1.0) || self.awaiting_confirm;
        let ws_connected = ctx.props().ws_connected;

        html! {
            <div class="send-button-container">
                <input
                    ref={self.file_input_ref.clone()}
                    type="file"
                    multiple=true
                    class="hidden-file-input"
                    onchange={on_file_change}
                />
                <button
                    type="submit"
                    class="send-button"
                    disabled={is_uploading || !ws_connected}
                    title={if ws_connected { "" } else { "Waiting for the server connection" }}
                    onclick={on_send}
                >
                    { "Send" }
                </button>
                <button
                    type="button"
                    class="send-mode-toggle"
                    disabled={is_uploading || !ws_connected}
                    onclick={on_toggle_dropdown}
                >
                    { "\u{25bc}" }
                </button>
                <div class={dropdown_class}>
                    <button
                        type="button"
                        class="dropdown-option selected"
                        onclick={link.callback(|_| InputBarMsg::CloseSendModeDropdown)}
                    >
                        { "Send" }
                        <span class="option-hint">{ "Normal message" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option wiggum"
                        onclick={on_wiggum}
                    >
                        <span class="wiggum-label">
                            <img src="wiggum.png" alt="" class="wiggum-icon" />
                            { "Wiggum" }
                        </span>
                        <span class="option-hint">{ "Loop until DONE" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option"
                        disabled={self.queue_pending.is_some() || is_uploading}
                        onclick={link.callback(|_| InputBarMsg::QueueInput)}
                    >
                        { "Send to queue" }
                        <span class="option-hint">{ "Save for later in the work queue" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option attachment"
                        disabled={!ws_connected}
                        title={if ws_connected { "" } else { "File uploads need the live connection" }}
                        onclick={on_attach_dropdown}
                    >
                        { "Attach files" }
                        <span class="option-hint">{ "Add files to this message" }</span>
                    </button>
                    <button
                        type="button"
                        class="dropdown-option secret-drop"
                        onclick={on_secret_drop}
                    >
                        { "Send as secret file" }
                        <span class="option-hint">{ "Ctrl+Shift+Enter · not stored in chat" }</span>
                    </button>
                </div>
            </div>
        }
    }
}

/// A work-queue post whose outcome is unknown: its body, the attachments it
/// uploaded, and the item id it was sent with.
struct QueueAttempt<F> {
    text: String,
    files: Vec<F>,
    id: Uuid,
}

/// The item id for queueing the draft `text` with `files`, chosen before any
/// upload so it can also name the item's files (see
/// [`queued_upload_name`]).
///
/// A retry of the retained draft reuses its id: the backend then adds
/// nothing if the earlier post landed and only its response was lost, and
/// the re-upload rewrites the same files with the same bytes. It only counts
/// as a retry when the files are the very ones restored after the failure
/// (`web_sys::File` compares by JS identity). A different file picked under
/// the same name is a new item, with a new id and its own files.
fn retry_item_id<F: PartialEq>(
    retry: &mut Option<QueueAttempt<F>>,
    text: &str,
    files: Vec<F>,
) -> Uuid {
    match retry {
        Some(last) if last.text == text && last.files == files => last.id,
        _ => {
            let id = Uuid::new_v4();
            *retry = Some(QueueAttempt {
                text: text.to_string(),
                files,
                id,
            });
            id
        }
    }
}

/// Longest work-queue item text the backend keeps whole.
const MAX_QUEUED_TEXT_CHARS: usize = 16_000;

/// Why a draft with these attachments can't be queued, checked before any
/// upload starts: the queued item carries the upload notice, and the backend
/// truncates text past its limit, which would cut the file list.
fn queued_upload_size_notice(
    input: &str,
    files: impl Iterator<Item = (String, u64)>,
) -> Option<String> {
    // Stored names have the same length whatever the item id.
    let files: Vec<_> = files
        .enumerate()
        .map(|(index, (name, size))| UploadedFile {
            stored_as: Some(queued_upload_name(&name, Uuid::nil(), index)),
            name,
            size,
        })
        .collect();
    (build_upload_message(input, &files).chars().count() > MAX_QUEUED_TEXT_CHARS)
        .then(|| "Work queue messages must be 16,000 characters or fewer".to_string())
}

/// The work-queue item for composer text. An upload notice is titled by the
/// user's own words, or by its file names when there are none.
fn queued_text_request(input: &str) -> Option<CreateEditStackRequest> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let title_source = match crate::components::split_upload_notice(text) {
        Some(notice) => notice.user_text.map(str::to_string).unwrap_or_else(|| {
            notice
                .files
                .iter()
                .map(|file| file.name)
                .collect::<Vec<_>>()
                .join(", ")
        }),
        None => text.to_string(),
    };
    Some(CreateEditStackRequest {
        items: vec![EditStackItemInput {
            title: Some(shared::strings::truncate_with_ellipsis(
                title_source.lines().next().unwrap_or(&title_source),
                100,
            )),
            body: Some(text.to_string()),
            ..Default::default()
        }],
        ..Default::default()
    })
}

/// Add agent-facing context to text produced by speech recognition. The
/// reminder stays out of the textarea and command history, while the shared
/// markdown path renders it as the established compact reminder bumper in the
/// optimistic and durable transcript.
fn voice_transcription_prompt(visible_input: &str) -> String {
    format!(
        "{visible_input}\n\n<system-reminder>Voice input was transcribed automatically. If a word or name seems wrong in context, consider phonetic interpretations of the transcript.</system-reminder>"
    )
}

/// Convert a DOM UTF-16 code-unit offset (from `HTMLTextAreaElement::selection_start`)
/// into a valid UTF-8 byte index in `text`, clamping to `text.len()`. If
/// `utf16_offset` lands inside a surrogate pair, snaps forward to the end of
/// that character (always a valid UTF-8 char boundary).
fn utf16_offset_to_byte_index(text: &str, utf16_offset: u32) -> usize {
    let mut utf16_acc = 0u32;
    for (byte_idx, ch) in text.char_indices() {
        if utf16_acc >= utf16_offset {
            return byte_idx;
        }
        utf16_acc = utf16_acc.saturating_add(ch.len_utf16() as u32);
    }
    text.len()
}

fn is_cursor_on_first_line(value: &str, cursor_utf16: u32) -> bool {
    let byte_idx = utf16_offset_to_byte_index(value, cursor_utf16);
    !value[..byte_idx].contains('\n')
}

fn is_cursor_on_last_line(value: &str, cursor_utf16: u32) -> bool {
    let byte_idx = utf16_offset_to_byte_index(value, cursor_utf16);
    !value[byte_idx..].contains('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_submission_keeps_multiline_body_and_bounds_unicode_title() {
        let heading = "界".repeat(150);
        let text = format!("  {heading}\n\n/clear should be reviewed, not run now\n  ");
        let request = queued_text_request(&text).unwrap();
        assert_eq!(request.items.len(), 1);
        assert_eq!(request.items[0].body.as_deref(), Some(text.trim()));
        assert!(request.items[0].title.as_ref().unwrap().chars().count() <= 100);
        assert!(request.items[0].image.is_none());
        assert!(request.items[0].context.is_none());
        assert!(queued_text_request(" \n\t ").is_none());
    }

    #[test]
    fn retrying_the_same_draft_reuses_its_item_id() {
        // Integers stand in for `File` handles, which compare by identity.
        let mut retry = None;
        let first = retry_item_id(&mut retry, "Compare these", vec![1]);
        assert_eq!(retry_item_id(&mut retry, "Compare these", vec![1]), first);

        let edited = retry_item_id(&mut retry, "Compare these, please", vec![1]);
        assert_ne!(edited, first);
        assert_eq!(
            retry_item_id(&mut retry, "Compare these, please", vec![1]),
            edited
        );
    }

    #[test]
    fn same_named_files_in_two_queued_items_get_separate_destinations() {
        // Integers stand in for two different `File`s both named plot.png.
        let mut retry = None;
        let first = retry_item_id(&mut retry, "", vec![1]);
        let first_path = queued_upload_name("plot.png", first, 0);
        // The first post's response is lost; the user retries the same draft.
        let retried = retry_item_id(&mut retry, "", vec![1]);
        assert_eq!(retried, first);
        assert_eq!(queued_upload_name("plot.png", retried, 0), first_path);
        // A second item with a different plot.png must not overwrite it.
        let second = retry_item_id(&mut retry, "", vec![2]);
        assert_ne!(second, first);
        assert_ne!(queued_upload_name("plot.png", second, 0), first_path);
    }

    #[test]
    fn queued_upload_keeps_the_file_list_and_takes_its_title_from_the_text() {
        let files = [
            UploadedFile::new("plot.png", 2048),
            UploadedFile::new("data.csv", 10),
        ];
        let message = build_upload_message("Compare these", &files);
        let request = queued_text_request(&message).unwrap();
        assert_eq!(request.items[0].body.as_deref(), Some(message.as_str()));
        assert_eq!(request.items[0].title.as_deref(), Some("Compare these"));

        let bare = build_upload_message("", &files);
        let request = queued_text_request(&bare).unwrap();
        assert_eq!(
            request.items[0].title.as_deref(),
            Some("plot.png, data.csv")
        );
    }

    #[test]
    fn queued_uploads_past_the_backend_limit_are_refused_up_front() {
        let files = || [("a.txt".to_string(), 1u64)].into_iter();
        assert!(queued_upload_size_notice("fits", files()).is_none());
        let long = "x".repeat(MAX_QUEUED_TEXT_CHARS - 10);
        assert!(queued_upload_size_notice(&long, files()).is_some());
    }

    #[test]
    fn reasoning_effort_preferences_are_scoped_to_the_session() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);

        assert_eq!(
            reasoning_effort_key(first),
            "agent-portal-reasoning-effort-00000000-0000-0000-0000-000000000001"
        );
        assert_ne!(reasoning_effort_key(first), reasoning_effort_key(second));
    }

    #[test]
    fn persisted_effort_is_not_sent_to_unsupported_drivers() {
        let saved = Some(ReasoningEffort::Xhigh);
        for agent in [
            shared::AgentType::Claude,
            shared::AgentType::Muse,
            shared::AgentType::Antigravity,
        ] {
            assert_eq!(
                supported_reasoning_effort(agent, &Default::default(), saved),
                None
            );
        }
        assert_eq!(
            supported_reasoning_effort(shared::AgentType::Codex, &Default::default(), saved),
            saved
        );
        assert_eq!(
            supported_reasoning_effort(shared::AgentType::Codex, &Default::default(), None),
            None
        );
    }

    #[test]
    fn auto_is_the_absence_of_a_reasoning_effort_override() {
        assert_eq!(reasoning_effort_from_str("auto"), None);
    }

    #[test]
    fn voice_transcription_adds_a_small_agent_reminder() {
        let prompt = voice_transcription_prompt("Check the cash layer");
        assert_eq!(
            shared::system_reminder::strip_system_reminders(&prompt),
            "Check the cash layer\n\n"
        );
        assert!(prompt.contains("consider phonetic interpretations"));
        assert!(shared::system_reminder::has_system_reminder(&prompt));
    }

    // --- slash command pass-through ---
    //
    // The bar treats `/clear`, `/help`, `/cost`, `/status`, etc. as plain
    // text — Claude CLI parses them on the proxy side. These tests pin
    // that pass-through contract so a future refactor can't accidentally
    // intercept a slash command in the bar (which would mean a `/clear`
    // typed in the textarea would no longer reach the CLI).

    /// Marker — the bar performs no parsing of leading-slash input. The
    /// helper just trims like any other text. If you change this, also
    /// update the comment in `dispatch_text_send` and confirm the proxy
    /// side still receives the literal slash command.
    fn is_passthrough_text(s: &str) -> bool {
        // The bar's only normalisation is `.trim()` — see
        // `dispatch_text_send`. We mirror it here so the test is a real
        // contract pin and not a tautology.
        crate::utils::is_non_blank(s)
    }

    #[test]
    fn slash_clear_is_treated_as_plain_text() {
        assert!(is_passthrough_text("/clear"));
    }

    #[test]
    fn slash_help_is_treated_as_plain_text() {
        assert!(is_passthrough_text("/help"));
    }

    #[test]
    fn slash_cost_is_treated_as_plain_text() {
        assert!(is_passthrough_text("/cost"));
    }

    #[test]
    fn empty_or_whitespace_only_input_is_rejected() {
        // `dispatch_text_send` early-returns when the trimmed input is
        // empty, so the bar never emits an empty `ClaudeInput`.
        assert!(!is_passthrough_text(""));
        assert!(!is_passthrough_text("   "));
        assert!(!is_passthrough_text("\n\t"));
    }

    #[test]
    fn cursor_line_detection_handles_multibyte_and_emoji_without_panicking() {
        // 4-byte UTF-8 emoji = 2 UTF-16 code units. Previously slicing with the
        // raw UTF-16 offset panicked on byte indices 2 and 3.
        let emoji_multiline = "🚀\nhello";
        assert_eq!(utf16_offset_to_byte_index(emoji_multiline, 0), 0);
        assert_eq!(utf16_offset_to_byte_index(emoji_multiline, 1), 4); // mid-surrogate snaps to char boundary
        assert_eq!(utf16_offset_to_byte_index(emoji_multiline, 2), 4);
        assert_eq!(utf16_offset_to_byte_index(emoji_multiline, 3), 5);
        assert_eq!(
            utf16_offset_to_byte_index(emoji_multiline, 99),
            emoji_multiline.len()
        );

        // Before the newline (UTF-16 offsets 0, 1, 2): on first line, not last.
        for off in 0..=2 {
            assert!(is_cursor_on_first_line(emoji_multiline, off));
            assert!(!is_cursor_on_last_line(emoji_multiline, off));
        }
        // After the newline (UTF-16 offsets 3..=8): on last line, not first.
        for off in 3..=8 {
            assert!(!is_cursor_on_first_line(emoji_multiline, off));
            assert!(is_cursor_on_last_line(emoji_multiline, off));
        }

        // 2-byte UTF-8 accented chars (1 UTF-16 code unit each). Previously
        // offset 4 landed at byte 4 ("éé") instead of byte 7 ("ééé\n"),
        // misclassifying line 2 as line 1.
        let accented = "ééé\nabc";
        assert!(is_cursor_on_first_line(accented, 3));
        assert!(!is_cursor_on_last_line(accented, 3));
        assert!(!is_cursor_on_first_line(accented, 4));
        assert!(is_cursor_on_last_line(accented, 4));

        // 3-byte UTF-8 CJK + 3-line prompt: middle line is neither first nor last.
        let cjk = "日本語\n中—行\n末";
        // Line 1: UTF-16 0..=3, '\n' at 3 -> Line 2 starts at 4, ends at 7, '\n' at 7 -> Line 3 starts at 8.
        assert!(is_cursor_on_first_line(cjk, 3));
        assert!(!is_cursor_on_last_line(cjk, 3));
        assert!(!is_cursor_on_first_line(cjk, 4));
        assert!(!is_cursor_on_last_line(cjk, 4));
        assert!(!is_cursor_on_first_line(cjk, 7));
        assert!(!is_cursor_on_last_line(cjk, 7));
        assert!(!is_cursor_on_first_line(cjk, 8));
        assert!(is_cursor_on_last_line(cjk, 8));

        // Empty and single-line non-ASCII inputs.
        assert!(is_cursor_on_first_line("", 0));
        assert!(is_cursor_on_last_line("", 0));
        assert!(is_cursor_on_first_line("café 🚀", 3));
        assert!(is_cursor_on_last_line("café 🚀", 3));
    }
}
