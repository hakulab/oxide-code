//! Out-of-process timer, cron, and model self-scheduling plugin for `oxide-code`.
//!
//! Persists one-shot timers, fixed-interval schedules, and timezone-aware 5-field cron jobs in
//! `$XDG_STATE_HOME/ox/schedules.json` by default. Exposes `/schedule` for interactive management
//! and deferred scheduling tools for the model over bidirectional NDJSON-RPC 2.0, delivering due
//! prompts via `host/enqueue_prompt` and reporting active standing schedules via
//! `host/standing_state`.

mod commands;
mod cron;
mod engine;
mod server;
mod store;
mod tools;

pub use self::server::serve;
