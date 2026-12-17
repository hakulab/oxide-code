//! Out-of-process declarative prompt and agent guard hooks plugin for `oxide-code`.
//!
//! Evaluates configured TOML `[[rules]]` on subscribed lifecycle events by delegating
//! single-shot prompt checks to `host/complete` and multi-turn agent checks to
//! `host/invoke_tool` (`invoke_subagent`).

pub mod config;
pub mod file_edits;
pub mod render;
pub mod server;
pub mod verdict;

pub use self::config::{
    AutoClassifierConfig, DEFAULT_AGENT_MAX_TURNS, DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS,
    DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS, DEFAULT_FILE_EDITS_ALLOW_PATHS,
    DEFAULT_FILE_EDITS_DENY_PATHS, DEFAULT_FILE_EDITS_SESSION_MODES, FileEditsConfig, GuardConfig,
    GuardErrorPolicy, GuardKind, GuardRule,
};
pub use self::file_edits::{CompiledFileEdits, FileEditsDecision};
pub use self::server::serve;
