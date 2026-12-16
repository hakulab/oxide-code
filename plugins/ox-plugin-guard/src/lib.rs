//! Out-of-process declarative prompt and agent guard hooks plugin for `oxide-code`.
//!
//! Evaluates configured TOML `[[rules]]` on subscribed lifecycle events by delegating
//! single-shot prompt checks to `host/complete` and multi-turn agent checks to
//! `host/invoke_tool` (`invoke_subagent`).

pub mod config;
pub mod render;
pub mod server;
pub mod verdict;

pub use self::config::{
    AutoClassifierConfig, DEFAULT_AGENT_MAX_TURNS, DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS,
    DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS, GuardConfig, GuardErrorPolicy, GuardKind, GuardRule,
};
pub use self::server::serve;
