//! Out-of-process `/stats` plugin for `oxide-code`.
//!
//! Records turn and tool telemetry from `TurnEnd` and `PostToolUse` hooks in
//! `$XDG_STATE_HOME/ox/stats.db` by default. Serves `/stats` over NDJSON-RPC 2.0,
//! returning a tabbed ANSI view, a Markdown table fallback, or exported HTML, JSON,
//! and Markdown analytics reports.

mod db;
mod export;
mod format;
mod html;
mod metrics;
mod open;
mod report;
mod server;
#[cfg(test)]
pub(crate) mod test_support;
mod view;

pub use self::db::{
    ActivityRhythm, AgentProfileUsageSummary, CURRENT_SCHEMA_VERSION, CostCoverage, DailyActivity,
    DailyTrendPoint, HEATMAP_DAYS, HourlyActivity, ModelUsageSummary, ProjectUsageSummary,
    ProviderUsageSummary, StatsDbError, StatsRange, StatsReport, StatsStore, SubagentBucket,
    SubagentSummary, ToolEvent, ToolUsageSummary, UsageEvent, UsageSummary, WeekdayActivity,
    default_stats_db_path, query_stats_report, query_stats_report_in_tz,
};
pub use self::export::{ReportFormat, default_report_dir, render_json_report};
pub use self::html::render_html_report;
pub use self::report::{format_full_markdown, format_usage_markdown};
pub use self::server::serve;
pub use self::view::{
    RenderContext, SessionContextSnapshot, StatsSort, StatsTheme, StatsView, ViewFilter, ViewTab,
    build_stats_view,
};
