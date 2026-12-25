//! Out-of-process declarative prompt and agent guard hooks plugin for `oxide-code`.
//!
//! Evaluates configured TOML `[[rules]]` on subscribed lifecycle events by delegating
//! single-shot prompt checks to `host/complete` and multi-turn agent checks to
//! `host/invoke_tool` (`invoke_subagent`).

mod circuit;
mod config;
mod diagnostic;
mod file_edits;
mod render;
mod server;
mod verdict;

pub use self::config::{
    AutoClassifierConfig, DEFAULT_AGENT_MAX_TURNS, DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS,
    DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS, FileEditsConfig, GuardConfig, GuardErrorPolicy, GuardKind,
    GuardRule, RuleOrigin, is_workspace_scoped_overlay_allow_path,
};
pub use self::file_edits::{CompiledFileEdits, FileEditsDecision};
pub use self::server::{serve, serve_with_overlays};
