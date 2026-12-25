//! Out-of-process `/stats` plugin for `oxide-code`.
//!
//! Records turn and tool telemetry from `TurnEnd` and `PostToolUse` hooks in
//! `$XDG_STATE_HOME/ox/stats.db` by default. Serves `/stats` over NDJSON-RPC 2.0,
//! returning a tabbed ANSI view, a Markdown table fallback, or a self-contained HTML
//! analytics report.

mod db;
mod format;
mod html;
mod metrics;
mod open;
mod report;
mod server;
#[cfg(test)]
pub(crate) mod test_support;
mod view;

pub use db::{
    CostCoverage, DailyActivity, DailyTrendPoint, ModelUsageSummary, StatsDbError, StatsRange,
    StatsReport, StatsStore, ToolEvent, ToolUsageSummary, UsageEvent, UsageSummary,
    default_stats_db_path, query_stats_report,
};
pub use html::{default_report_dir, render_html_report};
pub use report::format_usage_markdown;
pub use server::serve;
pub use view::{
    RenderContext, SessionContextSnapshot, StatsTheme, StatsView, ViewFilter, ViewTab,
    build_stats_view,
};
