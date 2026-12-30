//! Pure helpers extracted from `SessionView`.
//!
//! These functions take only typed arguments and return only typed results —
//! no `&self`, no `Context`, no DOM, no timers — so each one is independently
//! testable without mounting the Yew component. The orchestrator in
//! `component.rs` calls into them from inside the `update()` arms.
//!
//! See the per-function docstrings for which `SessionViewMsg` arm each helper
//! was extracted from.

mod activity;
mod edit_stack;
mod live_turns;
mod pending_sends;
mod replay_overlap;
mod tool_progress;

pub(crate) use activity::*;
pub(crate) use edit_stack::*;
pub(crate) use live_turns::*;
pub(crate) use pending_sends::*;
pub(crate) use replay_overlap::*;
pub(crate) use tool_progress::*;
