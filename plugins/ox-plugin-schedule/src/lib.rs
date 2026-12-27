//! Out-of-process timer, cron, and model self-scheduling plugin for `oxide-code`.
//!
//! Persists one-shot timers, fixed-interval schedules, and timezone-aware 5-field cron jobs in
//! `$XDG_STATE_HOME/ox/schedules.json` by default. Exposes `/schedule` for interactive management
//! and deferred model tools (`schedule_create`, `schedule_list`, `schedule_cancel`) over
//! bidirectional NDJSON-RPC 2.0, delivering due prompts via `host/enqueue_prompt` and reporting
//! active standing schedules via `host/standing_state`.

mod commands;
pub mod cron;
pub mod engine;
mod server;
pub mod store;
mod tools;

pub use self::server::serve;
