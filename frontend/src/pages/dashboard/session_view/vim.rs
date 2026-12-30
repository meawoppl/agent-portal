//! Modal ("vim-like") editing for the message-input textarea.
//!
//! This is an OPT-IN vim subset — enough to compose a message without pulling
//! in a heavy JS editor (which would violate the WASM constraints of the
//! frontend). Two modes exist:
//!
//! - **NORMAL** — motions (`h j k l`, `w b e`, `0 $`, `f/F/t/T` find-char,
//!   `gg G`), edits (`x`, `r` replace, `~` toggle-case,
//!   `dd`/`dw`/`D`/`C`/`cc`/`S`, `i a o O A I`), operators (`d`/`c`/`y`) over
//!   motions (including `dt.`/`cf)`/`yT,`) and text objects (`iw`/`aw`,
//!   `i(`/`a(`, `i"`…), paste (`p`/`P`), undo (`u`), and page scrolling of the
//!   conversation (`Ctrl-d/u/f/b`, `gg`, `G`).
//! - **INSERT** — typing inserts normally; `Esc` returns to NORMAL.
//!
//! The engine operates on the textarea's value as a `Vec<char>` with the cursor
//! tracked as a **char index**. The DOM's `selectionStart`/`setSelectionRange`
//! speak UTF-16 code units, so we convert at the boundary. Astral-plane
//! characters (emoji) count as a single "cell" here, which is close enough for
//! a chat box; full grapheme handling is out of scope.
//!
//! **Block cursor.** In NORMAL mode the caret is rendered as the classic vim
//! block by keeping a one-character DOM selection (`sel = idx..idx+1`) and
//! having the parent add a `vim-normal` CSS class to the textarea, so
//! `.message-input.vim-normal::selection` paints a solid block. At end-of-line
//! / empty input the selection collapses (no char to cover). INSERT mode
//! removes the class and collapses to a thin caret. The class is Yew-managed
//! (the parent reads `state.mode` when rendering) so a re-render can't wipe it;
//! this module only ever sets the *selection*, never the class.
//!
//! The textarea is uncontrolled (the parent `InputBar` never passes `value`
//! through Yew), so this module reads and writes the DOM element directly, the
//! same way `InputBar::set_input_text` does.

mod text;
use text::*;

use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlTextAreaElement, KeyboardEvent};

/// The two supported editing modes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VimMode {
    Normal,
    Insert,
}

impl VimMode {
    /// Short label shown in the mode indicator.
    pub fn label(self) -> &'static str {
        match self {
            VimMode::Normal => "NORMAL",
            VimMode::Insert => "INSERT",
        }
    }

    /// CSS classes for the indicator (base + per-mode modifier).
    pub fn css_class(self) -> &'static str {
        match self {
            VimMode::Normal => "vim-mode-indicator normal",
            VimMode::Insert => "vim-mode-indicator insert",
        }
    }
}

/// An operator awaiting a motion or text object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Delete,
    Change,
    Yank,
}

/// A find-character motion (`f`/`F`/`t`/`T`), which needs one more keystroke —
/// the target character — before it can resolve.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FindKind {
    /// `f` — forward, landing *on* the char.
    Find,
    /// `t` — forward, landing just *before* the char (till).
    Till,
    /// `F` — backward, landing *on* the char.
    FindBack,
    /// `T` — backward, landing just *after* the char (till).
    TillBack,
}

/// The multi-key sequence state machine. Only one of these is ever pending
/// between keystrokes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pending {
    /// Fresh — the next key starts a new command.
    None,
    /// An operator (`d`/`c`/`y`) is waiting for its motion, a doubled operator
    /// char (linewise), or a text-object introducer (`i`/`a`).
    Operator(Op),
    /// A text object is being built: operator + `i`(inner)/`a`(around) seen,
    /// awaiting the object selector (`w`, a delimiter, or a quote).
    TextObject { op: Op, around: bool },
    /// `r` seen — the next key is the replacement character.
    Replace,
    /// `g` seen — awaiting a second `g` (for `gg`).
    GPrefix,
    /// A find-character motion (`f`/`F`/`t`/`T`) is awaiting its target char.
    /// `op` is set when the motion follows an operator (`dt`, `cf`, `yT`, …);
    /// `None` for a bare cursor motion. `count` selects the Nth occurrence.
    Find {
        op: Option<Op>,
        kind: FindKind,
        count: usize,
    },
}

/// The yank/delete register. Charwise holds a fragment; linewise holds whole
/// line(s) without the trailing newline (paste re-adds it).
#[derive(Default, Clone)]
struct Register {
    text: String,
    linewise: bool,
}

/// Which conversation-scroll action a key maps to.
#[derive(Clone, Copy)]
enum Scroll {
    HalfDown,
    HalfUp,
    FullDown,
    FullUp,
    Top,
    Bottom,
}

const UNDO_LIMIT: usize = 100;

/// Per-input modal state.
///
/// Starts in INSERT: enabling vim mode should leave the textarea behaving like
/// an ordinary chat box (typing works, `Enter` sends). The user opts into
/// NORMAL with `Esc`. This keeps the feature unobtrusive for anyone who toggled
/// it on to try it out.
pub struct VimState {
    pub mode: VimMode,
    pending: Pending,
    /// Numeric count prefix accumulated in NORMAL mode (`3j`, `2dd`).
    count: Option<usize>,
    /// Internal paste register, populated by x/d/c/y.
    register: Register,
    /// Bounded undo stack of `(text, cursor)` snapshots pushed before each
    /// mutating op.
    undo: Vec<(String, usize)>,
}

impl Default for VimState {
    fn default() -> Self {
        Self {
            mode: VimMode::Insert,
            pending: Pending::None,
            count: None,
            register: Register::default(),
            undo: Vec::new(),
        }
    }
}

impl VimState {
    /// Reset the multi-key sequence machine (pending op + count).
    fn clear_pending(&mut self) {
        self.pending = Pending::None;
        self.count = None;
    }

    /// Whether a multi-key command is mid-flight (operator/text-object/`r`/`g`
    /// or a count prefix). Used so `Esc` cancels a half-typed command before it
    /// falls through to "leave the input for dashboard Nav mode".
    fn has_pending(&self) -> bool {
        !matches!(self.pending, Pending::None) || self.count.is_some()
    }

    /// Consume the pending count, defaulting to 1.
    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1).max(1)
    }

    /// Push a pre-mutation snapshot onto the bounded undo stack.
    fn push_undo(&mut self, text: &str, cursor: usize) {
        if self.undo.len() >= UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push((text.to_string(), cursor));
    }

    /// Pop the most recent snapshot, if any.
    fn pop_undo(&mut self) -> Option<(String, usize)> {
        self.undo.pop()
    }
}

/// Outcome of feeding a keydown to the modal engine.
pub enum VimHandled {
    /// The key was consumed by vim (default action already prevented).
    /// `rerender` is true when the mode changed or the text was edited, so the
    /// caller should re-render to refresh the indicator and re-sync its tracked
    /// text mirror.
    Consumed { rerender: bool },
    /// Not a vim key in the current mode — the caller should run its normal
    /// keydown logic (Enter-to-send, Arrow history, plain typing, …).
    Passthrough,
    /// NORMAL `Esc` with no pending command: vim reset itself to INSERT (block
    /// cursor collapsed) and blurred the textarea. The caller re-renders (to
    /// drop the `vim-normal` class) but must NOT `stop_propagation`, so the
    /// `Esc` bubbles to `use_keyboard_nav` and hands off to Nav mode.
    ExitToNav,
}

/// Feed a keydown event to the modal engine. Mutates `state`, applies any edit
/// directly to `textarea`, and calls `event.prevent_default()` for consumed
/// keys.
pub fn handle_key(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
) -> VimHandled {
    // Never intercept meta/alt chords — leave OS/browser shortcuts alone.
    if event.meta_key() || event.alt_key() {
        return VimHandled::Passthrough;
    }

    let key = event.key();

    // A lone modifier keydown (the Shift pressed to type `)` in `dt)`, say)
    // fires *before* the "real" character. Ignore these outright so a pending
    // multi-key command (`r`, `f`/`t`, …) waits for the actual char instead of
    // being cancelled by the modifier press.
    if matches!(
        key.as_str(),
        "Shift" | "Control" | "Alt" | "AltGraph" | "Meta" | "CapsLock"
    ) {
        return VimHandled::Passthrough;
    }

    match state.mode {
        VimMode::Insert => {
            // In INSERT, leave all Ctrl chords (copy/paste/voice) untouched.
            if event.ctrl_key() {
                return VimHandled::Passthrough;
            }
            if key == "Escape" {
                enter_normal(state, textarea);
                event.prevent_default();
                VimHandled::Consumed { rerender: true }
            } else {
                // Enter (send / newline), Arrows (history / cursor), and plain
                // typing all fall through to the existing handler.
                VimHandled::Passthrough
            }
        }
        VimMode::Normal => handle_normal(state, textarea, event, &key),
    }
}

fn handle_normal(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    key: &str,
) -> VimHandled {
    // Ctrl chords in NORMAL: only the page-scroll set is ours; everything else
    // (Ctrl+C/V/A, refresh, …) passes through.
    if event.ctrl_key() {
        let scroll = match key {
            "d" => Some(Scroll::HalfDown),
            "u" => Some(Scroll::HalfUp),
            "f" => Some(Scroll::FullDown),
            "b" => Some(Scroll::FullUp),
            _ => None,
        };
        return match scroll {
            Some(s) => {
                scroll_messages(textarea, s);
                event.prevent_default();
                VimHandled::Consumed { rerender: false }
            }
            None => VimHandled::Passthrough,
        };
    }

    // Even in NORMAL mode, keep Enter sending and let the Arrow keys drive
    // command history / native caret movement (matches the non-vim contract).
    if matches!(
        key,
        "Enter" | "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight"
    ) {
        state.clear_pending();
        return VimHandled::Passthrough;
    }

    let text: Vec<char> = textarea.value().chars().collect();
    let cursor = read_cursor(textarea, &text);

    match state.pending {
        Pending::Replace => return resolve_replace(state, textarea, event, key, &text, cursor),
        Pending::GPrefix => return resolve_g(state, textarea, event, key),
        Pending::Find { op, kind, count } => {
            return resolve_find(
                state,
                textarea,
                event,
                key,
                &text,
                cursor,
                FindMotion { op, kind, count },
            );
        }
        Pending::TextObject { op, around } => {
            return resolve_text_object(state, textarea, event, key, &text, cursor, (op, around));
        }
        Pending::Operator(op) => {
            return resolve_operator(state, textarea, event, key, &text, cursor, op);
        }
        Pending::None => {}
    }

    // --- Fresh key: numeric count prefix -----------------------------------
    if let Some(d) = key.chars().next().filter(|c| c.is_ascii_digit()) {
        let d = d as usize - '0' as usize;
        // A leading `0` is the line-start motion, not a count digit.
        if d != 0 || state.count.is_some() {
            state.count = Some(state.count.unwrap_or(0).saturating_mul(10) + d);
            event.prevent_default();
            return VimHandled::Consumed { rerender: false };
        }
    }

    // --- Plain motions (count-aware) ---------------------------------------
    if let Some(mut target) = simple_motion_target(key, &text, cursor) {
        let n = state.take_count();
        // Re-apply the motion `n` times for counts like `3w`.
        for _ in 1..n {
            target = simple_motion_target(key, &text, target).unwrap_or(target);
        }
        return motion(textarea, &text, event, target);
    }

    match key {
        // Enter INSERT ------------------------------------------------------
        "i" => enter_insert_at(state, textarea, event, &text, cursor),
        "a" => enter_insert_at(state, textarea, event, &text, (cursor + 1).min(text.len())),
        "A" => {
            let le = line_end(&text, cursor);
            enter_insert_at(state, textarea, event, &text, le)
        }
        "I" => {
            let fnb = first_non_blank(&text, cursor);
            enter_insert_at(state, textarea, event, &text, fnb)
        }
        "o" => {
            let cur: String = text.iter().collect();
            state.push_undo(&cur, cursor);
            let (new_text, new_cursor) = open_line_below(&text, cursor);
            set_text(textarea, &new_text);
            state.mode = VimMode::Insert;
            move_cursor(textarea, &new_text, new_cursor);
            state.clear_pending();
            event.prevent_default();
            VimHandled::Consumed { rerender: true }
        }
        "O" => {
            let cur: String = text.iter().collect();
            state.push_undo(&cur, cursor);
            let (new_text, new_cursor) = open_line_above(&text, cursor);
            set_text(textarea, &new_text);
            state.mode = VimMode::Insert;
            move_cursor(textarea, &new_text, new_cursor);
            state.clear_pending();
            event.prevent_default();
            VimHandled::Consumed { rerender: true }
        }

        // Deletes / changes -------------------------------------------------
        "x" => {
            let (start, end) = counted_delete_range(&text, cursor, state.take_count());
            edit_range(state, textarea, event, &text, Op::Delete, start, end)
        }
        "s" => {
            let (start, end) = counted_delete_range(&text, cursor, state.take_count());
            edit_range(state, textarea, event, &text, Op::Change, start, end)
        }
        "D" => {
            let le = line_end(&text, cursor);
            edit_range(state, textarea, event, &text, Op::Delete, cursor, le)
        }
        "C" => {
            let le = line_end(&text, cursor);
            edit_range(state, textarea, event, &text, Op::Change, cursor, le)
        }
        "S" => linewise_op(state, textarea, event, &text, cursor, Op::Change, 1),

        // Operators (await motion / text object) ----------------------------
        "d" => set_operator(state, event, Op::Delete),
        "c" => set_operator(state, event, Op::Change),
        "y" => set_operator(state, event, Op::Yank),

        // Find-character motions (await the target char) --------------------
        "f" => set_find(state, event, None, FindKind::Find),
        "F" => set_find(state, event, None, FindKind::FindBack),
        "t" => set_find(state, event, None, FindKind::Till),
        "T" => set_find(state, event, None, FindKind::TillBack),

        // Replace / toggle-case --------------------------------------------
        "r" => {
            state.pending = Pending::Replace;
            event.prevent_default();
            VimHandled::Consumed { rerender: false }
        }
        "~" => {
            let n = state.take_count();
            let cur: String = text.iter().collect();
            let (mut v, mut c) = (text.clone(), cursor);
            let mut changed = false;
            for _ in 0..n {
                let (nv, nc) = toggle_case(&v, c);
                if nv != v {
                    changed = true;
                }
                v = nv;
                c = nc;
            }
            if changed {
                state.push_undo(&cur, cursor);
                set_text(textarea, &v);
            }
            place_block(textarea, &v, c);
            state.clear_pending();
            event.prevent_default();
            VimHandled::Consumed { rerender: changed }
        }

        // Paste -------------------------------------------------------------
        "p" => paste_cmd(state, textarea, event, &text, cursor, true),
        "P" => paste_cmd(state, textarea, event, &text, cursor, false),

        // Undo --------------------------------------------------------------
        "u" => {
            if let Some((prev, prev_cursor)) = state.pop_undo() {
                let v: Vec<char> = prev.chars().collect();
                set_text(textarea, &v);
                place_block(textarea, &v, prev_cursor.min(v.len()));
                state.clear_pending();
                event.prevent_default();
                VimHandled::Consumed { rerender: true }
            } else {
                state.clear_pending();
                event.prevent_default();
                VimHandled::Consumed { rerender: false }
            }
        }

        // Scroll top/bottom -------------------------------------------------
        "g" => {
            state.pending = Pending::GPrefix;
            event.prevent_default();
            VimHandled::Consumed { rerender: false }
        }
        "G" => {
            scroll_messages(textarea, Scroll::Bottom);
            state.clear_pending();
            event.prevent_default();
            VimHandled::Consumed { rerender: false }
        }

        "Escape" => {
            if state.has_pending() {
                // A command is half-typed (`d`, `2`, `di`, `r`, `g`…) — `Esc`
                // cancels it and stays in NORMAL, like real vim.
                state.clear_pending();
                place_block(textarea, &text, cursor);
                event.prevent_default();
                VimHandled::Consumed { rerender: false }
            } else {
                // Clean NORMAL: a second `Esc` drops out of the input into the
                // dashboard's keyboard-nav (Nav mode). Reset to INSERT first —
                // this collapses the block cursor and means returning to the box
                // (via Nav mode's `i`, which refocuses it) lands ready to type.
                // Then blur so nav keys reach the nav hook instead of vim, and
                // return ExitToNav so the caller re-renders but lets the Esc
                // bubble to the nav hook. First Esc (INSERT→NORMAL) is still
                // consumed, so it takes two presses to leave.
                state.mode = VimMode::Insert;
                state.clear_pending();
                move_cursor(textarea, &text, cursor);
                hand_off_to_nav(textarea);
                VimHandled::ExitToNav
            }
        }
        _ => {
            // Swallow any other single printable character so stray letters
            // never leak into the textarea while in NORMAL mode. Let genuine
            // control keys (Tab, function keys, …) through.
            state.clear_pending();
            if key.chars().count() == 1 {
                event.prevent_default();
                VimHandled::Consumed { rerender: false }
            } else {
                VimHandled::Passthrough
            }
        }
    }
}

// --- Sequence resolvers -----------------------------------------------------

fn set_operator(state: &mut VimState, event: &KeyboardEvent, op: Op) -> VimHandled {
    state.pending = Pending::Operator(op);
    event.prevent_default();
    VimHandled::Consumed { rerender: false }
}

/// Arm a find-character motion (`f`/`F`/`t`/`T`), optionally under an operator.
/// The pending count is consumed now so it selects the Nth occurrence (`2fx`).
fn set_find(
    state: &mut VimState,
    event: &KeyboardEvent,
    op: Option<Op>,
    kind: FindKind,
) -> VimHandled {
    let count = state.take_count();
    state.pending = Pending::Find { op, kind, count };
    event.prevent_default();
    VimHandled::Consumed { rerender: false }
}

/// Find-motion operands, bundled out of the `Pending::Find` slot so
/// `resolve_find` stays under the argument-count lint.
struct FindMotion {
    op: Option<Op>,
    kind: FindKind,
    count: usize,
}

/// Resolve a find-character motion once its target char arrives. As a bare
/// motion it moves the block caret; under an operator it deletes/changes/yanks
/// the spanned range. A missing char (`Esc`, non-printable) or no match on the
/// line cancels with the buffer untouched — matching vim.
fn resolve_find(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    key: &str,
    text: &[char],
    cursor: usize,
    motion: FindMotion,
) -> VimHandled {
    state.clear_pending();
    event.prevent_default();

    // The target: exactly one printable char. Esc / multi-char keys cancel.
    let ch = {
        let mut it = key.chars();
        match (it.next(), it.next()) {
            (Some(c), None) if key != "Escape" => Some(c),
            _ => None,
        }
    };

    let matched = ch.and_then(|c| find_char_match(text, cursor, c, motion.kind, motion.count));
    let Some(m) = matched else {
        // No char or no match on the line — leave everything as-is.
        place_block(textarea, text, cursor);
        return VimHandled::Consumed { rerender: false };
    };

    match motion.op {
        None => {
            place_block(textarea, text, find_motion_target(m, motion.kind));
            VimHandled::Consumed { rerender: false }
        }
        Some(op) => {
            let (start, end) = find_operator_range(cursor, m, motion.kind);
            edit_range(state, textarea, event, text, op, start, end)
        }
    }
}

fn resolve_operator(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    key: &str,
    text: &[char],
    cursor: usize,
    op: Op,
) -> VimHandled {
    // `i`/`a` introduce a text object.
    match key {
        "i" => {
            state.pending = Pending::TextObject { op, around: false };
            event.prevent_default();
            return VimHandled::Consumed { rerender: false };
        }
        "a" => {
            state.pending = Pending::TextObject { op, around: true };
            event.prevent_default();
            return VimHandled::Consumed { rerender: false };
        }
        // Find-character motions as operator targets (`dt.`, `cf)`, `yT,`, …):
        // capture the kind and wait for the target char.
        "f" => return set_find(state, event, Some(op), FindKind::Find),
        "F" => return set_find(state, event, Some(op), FindKind::FindBack),
        "t" => return set_find(state, event, Some(op), FindKind::Till),
        "T" => return set_find(state, event, Some(op), FindKind::TillBack),
        _ => {}
    }

    // Doubled operator (`dd`/`cc`/`yy`) → linewise.
    let doubled = matches!(
        (op, key),
        (Op::Delete, "d") | (Op::Change, "c") | (Op::Yank, "y")
    );
    if doubled {
        let n = state.take_count();
        return linewise_op(state, textarea, event, text, cursor, op, n);
    }

    // Operator over a motion (`dw`, `d$`, `de`, `y0`, …).
    if let Some((start, end)) = operator_motion_range(key, text, cursor) {
        state.count = None;
        return edit_range(state, textarea, event, text, op, start, end);
    }

    // Unknown motion — cancel and swallow.
    state.clear_pending();
    event.prevent_default();
    VimHandled::Consumed { rerender: false }
}

fn resolve_text_object(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    key: &str,
    text: &[char],
    cursor: usize,
    spec: (Op, bool),
) -> VimHandled {
    let (op, around) = spec;
    let kind = text_object_kind(key);
    let range = kind.and_then(|k| text_object_range(text, cursor, k, around));
    state.count = None;
    match range {
        Some((start, end)) => edit_range(state, textarea, event, text, op, start, end),
        None => {
            state.clear_pending();
            event.prevent_default();
            VimHandled::Consumed { rerender: false }
        }
    }
}

fn resolve_replace(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    key: &str,
    text: &[char],
    cursor: usize,
) -> VimHandled {
    state.clear_pending();
    // The replacement char: a single printable char, or Enter → newline.
    let repl = if key == "Enter" {
        Some('\n')
    } else if key == "Escape" {
        None
    } else {
        let mut it = key.chars();
        match (it.next(), it.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        }
    };
    if let Some(ch) = repl {
        if cursor < text.len() && text[cursor] != '\n' {
            let cur: String = text.iter().collect();
            state.push_undo(&cur, cursor);
            let v = replace_char(text, cursor, ch);
            set_text(textarea, &v);
            place_block(textarea, &v, cursor);
            event.prevent_default();
            return VimHandled::Consumed { rerender: true };
        }
    }
    place_block(textarea, text, cursor);
    event.prevent_default();
    VimHandled::Consumed { rerender: false }
}

fn resolve_g(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    key: &str,
) -> VimHandled {
    state.clear_pending();
    if key == "g" {
        scroll_messages(textarea, Scroll::Top);
    }
    event.prevent_default();
    VimHandled::Consumed { rerender: false }
}

/// Enter INSERT mode with the caret collapsed at `idx`.
fn enter_insert_at(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    text: &[char],
    idx: usize,
) -> VimHandled {
    state.mode = VimMode::Insert;
    state.clear_pending();
    move_cursor(textarea, text, idx);
    event.prevent_default();
    VimHandled::Consumed { rerender: true }
}

/// Apply an operator over a charwise `[start, end)` range. Handles register
/// capture, undo snapshot, cursor placement, and INSERT transition for
/// `Change`. Linewise operators go through `linewise_op` instead.
fn edit_range(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    text: &[char],
    op: Op,
    start: usize,
    end: usize,
) -> VimHandled {
    state.clear_pending();
    event.prevent_default();

    let (start, end) = (start.min(text.len()), end.min(text.len()));
    let removed: String = if start < end {
        text[start..end].iter().collect()
    } else {
        String::new()
    };

    match op {
        Op::Yank => {
            state.register = Register {
                text: removed,
                linewise: false,
            };
            // Yank leaves the buffer unchanged; move the caret to the range
            // start (vim behavior for most yanks).
            place_block(textarea, text, start);
            VimHandled::Consumed { rerender: false }
        }
        Op::Delete | Op::Change => {
            let cur: String = text.iter().collect();
            state.push_undo(&cur, start.min(text.len()));
            state.register = Register {
                text: removed,
                linewise: false,
            };
            let (v, c) = remove_range(text, start, end);
            set_text(textarea, &v);
            if op == Op::Change {
                state.mode = VimMode::Insert;
                move_cursor(textarea, &v, c);
            } else {
                place_block(textarea, &v, c);
            }
            VimHandled::Consumed { rerender: true }
        }
    }
}

/// Linewise operator over `n` lines starting at the cursor's line.
fn linewise_op(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    text: &[char],
    cursor: usize,
    op: Op,
    n: usize,
) -> VimHandled {
    state.clear_pending();
    event.prevent_default();

    let ls = line_start(text, cursor);
    // End of the nth line down (inclusive of its content, exclusive of the
    // final trailing newline).
    let mut le = line_end(text, cursor);
    for _ in 1..n {
        if le >= text.len() {
            break;
        }
        le = line_end(text, le + 1);
    }
    let content: String = text[ls..le.min(text.len())].iter().collect();

    match op {
        Op::Yank => {
            state.register = Register {
                text: content,
                linewise: true,
            };
            place_block(textarea, text, ls);
            VimHandled::Consumed { rerender: false }
        }
        Op::Delete => {
            let cur: String = text.iter().collect();
            state.push_undo(&cur, ls);
            state.register = Register {
                text: content,
                linewise: true,
            };
            let (v, c) = delete_lines(text, ls, le);
            set_text(textarea, &v);
            place_block(textarea, &v, c);
            VimHandled::Consumed { rerender: true }
        }
        Op::Change => {
            // `cc`/`S`: keep the line but blank its content, enter INSERT.
            let cur: String = text.iter().collect();
            state.push_undo(&cur, ls);
            state.register = Register {
                text: content,
                linewise: true,
            };
            let (v, c) = remove_range(text, ls, le.min(text.len()));
            set_text(textarea, &v);
            state.mode = VimMode::Insert;
            move_cursor(textarea, &v, c);
            VimHandled::Consumed { rerender: true }
        }
    }
}

fn paste_cmd(
    state: &mut VimState,
    textarea: &HtmlTextAreaElement,
    event: &KeyboardEvent,
    text: &[char],
    cursor: usize,
    after: bool,
) -> VimHandled {
    state.clear_pending();
    event.prevent_default();
    if state.register.text.is_empty() {
        place_block(textarea, text, cursor);
        return VimHandled::Consumed { rerender: false };
    }
    let cur: String = text.iter().collect();
    state.push_undo(&cur, cursor);
    let (v, c) = paste(text, cursor, &state.register, after);
    set_text(textarea, &v);
    place_block(textarea, &v, c);
    VimHandled::Consumed { rerender: true }
}

/// Apply a pure cursor motion: prevent default and move the block caret.
fn motion(
    textarea: &HtmlTextAreaElement,
    text: &[char],
    event: &KeyboardEvent,
    target: usize,
) -> VimHandled {
    place_block(textarea, text, target);
    event.prevent_default();
    VimHandled::Consumed { rerender: false }
}

/// Switch to NORMAL mode, nudging the caret one cell left (vim moves off the
/// just-typed character), clamped to the start of the current line.
fn enter_normal(state: &mut VimState, textarea: &HtmlTextAreaElement) {
    state.mode = VimMode::Normal;
    state.clear_pending();
    let text: Vec<char> = textarea.value().chars().collect();
    let cursor = read_cursor(textarea, &text);
    let ls = line_start(&text, cursor);
    let new = if cursor > ls { cursor - 1 } else { cursor };
    place_block(textarea, &text, new);
}

// --- DOM boundary helpers ---------------------------------------------------

fn read_cursor(textarea: &HtmlTextAreaElement, text: &[char]) -> usize {
    let off = textarea.selection_start().ok().flatten().unwrap_or(0);
    utf16_to_char_idx(text, off)
}

/// Collapse the caret at `idx` (INSERT-mode thin caret / mode transitions).
fn move_cursor(textarea: &HtmlTextAreaElement, text: &[char], idx: usize) {
    let off = char_idx_to_utf16(text, idx);
    let _ = textarea.set_selection_range(off, off);
}

/// Place the NORMAL-mode block caret: a one-char selection covering the cell at
/// `idx`, or a collapsed caret at end-of-line / empty input.
fn place_block(textarea: &HtmlTextAreaElement, text: &[char], idx: usize) {
    let idx = clamp_normal_cursor(text, idx);
    let start = char_idx_to_utf16(text, idx);
    let at_eol = idx >= text.len() || text[idx] == '\n';
    let end = if at_eol {
        start
    } else {
        char_idx_to_utf16(text, idx + 1)
    };
    let _ = textarea.set_selection_range(start, end);
}

/// Write `text` to the DOM element and auto-resize it. Does not move the caret;
/// callers position it via `place_block` / `move_cursor`.
fn set_text(textarea: &HtmlTextAreaElement, text: &[char]) {
    let s: String = text.iter().collect();
    textarea.set_value(&s);
    autosize(textarea, &s);
}

/// Resize the textarea to fit its content (mirrors `InputBar::set_input_text`).
fn autosize(textarea: &HtmlTextAreaElement, text: &str) {
    let el: &Element = textarea.as_ref();
    if text.is_empty() {
        el.remove_attribute("style").ok();
    } else {
        el.set_attribute("style", "height: 0; overflow-y: hidden")
            .ok();
        el.set_attribute("style", &format!("height: {}px", textarea.scroll_height()))
            .ok();
    }
}

/// Scroll the conversation transcript container (`.session-view-messages`) for
/// this session. Discovered by walking up from the textarea to the enclosing
/// `.session-view` and querying its scrollable messages pane — this keeps the
/// right pane scrolling when several session views are on screen. Uses
/// `set_scroll_top` (which clamps) so no smooth-scroll web-sys feature is
/// needed.
fn scroll_messages(textarea: &HtmlTextAreaElement, kind: Scroll) {
    let el: &Element = textarea.as_ref();
    let Some(view) = el.closest(".session-view").ok().flatten() else {
        return;
    };
    let Some(msgs) = view.query_selector(".session-view-messages").ok().flatten() else {
        return;
    };
    let ch = msgs.client_height();
    let sh = msgs.scroll_height();
    let st = msgs.scroll_top();
    let target = match kind {
        Scroll::HalfDown => st + ch / 2,
        Scroll::HalfUp => st - ch / 2,
        Scroll::FullDown => st + ch,
        Scroll::FullUp => st - ch,
        Scroll::Top => 0,
        Scroll::Bottom => sh,
    };
    msgs.set_scroll_top(target);
}

/// Hand keyboard control from the input box to the dashboard's `use_keyboard_nav`
/// hook when NORMAL `Esc` drops into Nav mode. Focus is moved onto the nav
/// container (`.focus-flow-container`, which is `tabindex=0`) rather than merely
/// blurred: a bare `blur()` sends focus to `<body>`, an *ancestor* of the
/// container, so its `onkeydown` would never fire and Nav-mode keys (j/k/i/…)
/// would be dead. Focusing the container makes keydowns target it directly.
fn hand_off_to_nav(textarea: &HtmlTextAreaElement) {
    if let Some(container) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(".focus-flow-container").ok().flatten())
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let _ = container.focus();
    } else {
        // Fallback: at least drop focus so vim stops consuming keys.
        let html_el: &web_sys::HtmlElement = textarea.as_ref();
        let _ = html_el.blur();
    }
}

#[cfg(test)]
mod tests;
