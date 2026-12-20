//! Out-of-process `/stats` plugin for `oxide-code`.
//!
//! Records turn and tool telemetry from `TurnEnd` and `PostToolUse` hooks in
//! `$XDG_STATE_HOME/ox/stats.db` by default. Serves `/stats` over NDJSON-RPC 2.0,
//! returning a tabbed ANSI view with a Markdown table fallback.

pub mod db;
pub mod report;
pub mod server;
pub mod view;

pub use db::{
    DailyActivity, ModelUsageSummary, StatsDbError, StatsRange, StatsReport, StatsStore, ToolEvent,
    ToolUsageSummary, UsageEvent, UsageSummary, default_stats_db_path, query_stats_report,
};
pub use report::format_usage_markdown;
pub use server::serve;
pub use view::{
    RenderContext, SessionContextSnapshot, StatsTheme, StatsView, ViewFilter, ViewTab,
    build_stats_view,
};
