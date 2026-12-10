//! Out-of-process `/stats` plugin for `oxide-code`.
//!
//! Queries the host's SQLite state DB over NDJSON-RPC 2.0, returning a 4-tab declarative
//! `PluginView` (`Overview`, `Models`, `Tools`, `Context`) and a Markdown table fallback.

pub mod db;
pub mod report;
pub mod server;
pub mod view;

pub use db::{
    DailyActivity, ModelUsageSummary, StatsRange, StatsReport, ToolUsageSummary, UsageSummary,
    query_stats_report,
};
pub use report::format_usage_markdown;
pub use server::serve;
pub use view::{PluginView, SessionContextSnapshot, build_stats_view};
