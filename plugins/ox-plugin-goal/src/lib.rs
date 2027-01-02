//! Out-of-process goal loop and completeness gate plugin for `oxide-code`.
//!
//! Manages per-session autonomous goal loops via `/goal`, deferred model tools, `TurnEnd` cost
//! accounting, and `Stop` hook verification over bidirectional NDJSON-RPC 2.0.

mod commands;
mod config;
mod server;
mod state;
mod tools;
mod verdict;

pub use self::config::GoalConfig;
pub use self::server::{GoalServerOptions, serve};
