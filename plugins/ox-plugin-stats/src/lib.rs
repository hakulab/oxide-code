//! Out-of-process `/stats` plugin for `oxide-code`.
//!
//! Queries the host's SQLite state database over NDJSON-RPC 2.0 and renders usage statistics for
//! `day`, `week`, `month`, or `all` as a Markdown table.

pub mod db;
pub mod report;
pub mod server;

pub use db::{ModelUsageSummary, StatsRange, UsageSummary};
pub use report::format_usage_markdown;
pub use server::serve;
