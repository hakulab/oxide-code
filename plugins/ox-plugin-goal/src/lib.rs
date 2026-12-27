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

pub use self::commands::{GOAL_COMMAND_NAME, GoalCommand};
pub use self::config::{
    CompletenessGateConfig, DEFAULT_COMPLETENESS_MAX_STOP_BLOCKS, DEFAULT_COOLDOWN_SECS,
    DEFAULT_MAX_BACKOFF_SECS, DEFAULT_MAX_DURATION_SECS, DEFAULT_MAX_ROUNDS, GoalConfig,
};
pub use self::server::{MAX_CONSECUTIVE_VERIFIER_ERRORS, serve, serve_with_overlays};
pub use self::state::{
    GoalBudgetOverrides, GoalLifecycleEffect, GoalState, GoalStatus, GoalStore, validate_session_id,
};
pub use self::tools::{TOOL_GOAL_REPORT, TOOL_GOAL_STATUS, TOOL_GOAL_UPDATE};
pub use self::verdict::{GoalVerdict, VerdictKind, parse_verdict};
