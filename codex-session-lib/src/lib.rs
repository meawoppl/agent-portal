//! Codex Session Library
//!
//! Codex-specific backend for [`session_lib`]: defines [`CodexAgent`] (the
//! per-agent dispatch type) and the `codex_io_task` that owns the `codex
//! app-server` process. Construct `Session<CodexAgent>` to get a Codex-
//! backed session.

pub mod agent;
pub mod auth;
mod classifier;
mod cost;
mod events;
mod generated_media;
mod handler;
mod helpers;
pub mod imports;
mod io_task;
pub mod login;

pub use agent::CodexAgent;
pub use classifier::CodexClassifier;
