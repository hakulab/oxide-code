//! Out-of-process conversation compaction plugin for `oxide-code`.
//!
//! Handles `compaction/compact` over NDJSON-RPC 2.0 by building the compaction system prompt and
//! transcript, delegating summarization back to the host via `host/complete`, and returning
//! `{ "summary": ... }`.

mod prompt;
mod protocol;
mod server;
mod transcript;

pub use self::server::serve;
