//! Out-of-process declarative prompt and agent guard hooks plugin for `oxide-code`.
//!
//! Evaluates configured TOML `[[rules]]` on subscribed lifecycle events by delegating
//! single-shot prompt checks to `host/complete` and multi-turn agent checks to
//! `host/invoke_tool` (`invoke_subagent`).

mod circuit;
mod commands;
mod config;
mod diagnostic;
mod file_edits;
mod mcp;
mod render;
mod server;
mod verdict;

pub use self::config::GuardConfig;
pub use self::server::{GuardServerOptions, serve};
