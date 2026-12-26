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

use std::path::{Path, PathBuf};

pub use self::db::{
    ActivityRhythm, AgentProfileUsageSummary, CURRENT_SCHEMA_VERSION, CostCoverage, DailyActivity,
    DailyTrendPoint, HourlyActivity, ModelUsageSummary, ProjectUsageSummary, ProviderUsageSummary,
    StatsDbError, StatsRange, StatsReport, StatsStore, SubagentBucket, SubagentSummary, ToolEvent,
    ToolUsageSummary, UsageEvent, UsageSummary, WeekdayActivity, default_stats_db_path,
    query_stats_report, query_stats_report_in_tz,
};
pub use self::export::{ReportFormat, default_report_dir, render_json_report};
pub use self::html::render_html_report;
pub use self::report::{format_full_markdown, format_usage_markdown};
pub use self::server::serve;
pub use self::view::{
    RenderContext, SessionContextSnapshot, StatsTheme, StatsView, ViewFilter, ViewTab,
    build_stats_view,
};

pub(crate) fn resolve_override_path(
    config_path: Option<&Path>,
    env_var: &str,
    default_path: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = config_path
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os(env_var)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_path()
}
