//! Report format definitions, private atomic report file writer, and JSON export renderer.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ox_sys::{fs as ox_fs, xdg};
use serde::Serialize;

use crate::db::{
    ActivityRhythm, AgentProfileUsageSummary, CostCoverage, DailyActivity, DailyTrendPoint,
    HourlyActivity, ModelUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsRange,
    StatsReport, SubagentBucket, SubagentSummary, ToolUsageSummary, WeekdayActivity,
};
use crate::format::{format_filename_timestamp, format_iso_timestamp, format_weekday};
use crate::metrics::{i64_to_f64, range_active_days_count};
use crate::resolve_override_path;

const OX_STATS_REPORT_DIR_ENV: &str = "OX_STATS_REPORT_DIR";
const JSON_REPORT_SCHEMA_VERSION: u32 = 1;

/// Supported output formats for `/stats report`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFormat {
    /// Self-contained single-file HTML analytics report.
    Html,
    /// Pretty-printed JSON analytics export (`schema_version = 1`).
    Json,
    /// Full GitHub Flavored Markdown analytics report.
    Markdown,
}

impl ReportFormat {
    /// Parses a `--format` argument value case-insensitively.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "html" => Ok(Self::Html),
            "json" => Ok(Self::Json),
            "md" | "markdown" => Ok(Self::Markdown),
            _ => Err(format!(
                "invalid report format {raw:?}: expected html, json, or md"
            )),
        }
    }

    /// Returns the lowercase file extension without a leading dot.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Json => "json",
            Self::Markdown => "md",
        }
    }

    /// Returns a human-readable format label for command descriptions and messages.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Html => "HTML",
            Self::Json => "JSON",
            Self::Markdown => "Markdown",
        }
    }
}

pub(crate) fn resolve_report_dir(config_report_dir: Option<&Path>) -> Option<PathBuf> {
    resolve_override_path(
        config_report_dir,
        OX_STATS_REPORT_DIR_ENV,
        default_report_dir,
    )
}

/// Returns the default directory for generated reports (`$XDG_STATE_HOME/ox/reports`).
pub fn default_report_dir() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("reports"))
}

pub(crate) fn report_filename(range: StatsRange, format: ReportFormat, now_ms: i64) -> String {
    let stamp = format_filename_timestamp(now_ms);
    let slug = range.filename_slug();
    let ext = format.extension();
    format!("stats-report-{slug}-{stamp}.{ext}")
}

/// Writes `bytes` atomically to `report_dir/filename`, enforcing `0o700` directory and `0o600`
/// file permissions, and returns an absolute path to the written file.
pub(crate) fn write_report_file(
    report_dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    ox_fs::ensure_private_dir(report_dir)?;
    let target = report_dir.join(filename);
    ox_fs::atomic_write_private(&target, bytes)?;
    match fs::canonicalize(&target) {
        Ok(canonical) => Ok(canonical),
        Err(_) if target.is_absolute() => Ok(target),
        Err(_) => std::env::current_dir().map(|cwd| cwd.join(&target)),
    }
}

#[derive(Serialize)]
struct JsonReport<'a> {
    schema_version: u32,
    generated_at: String,
    range: JsonRange,
    summary: JsonSummary<'a>,
    by_model: Vec<JsonModelRow<'a>>,
    by_provider: Vec<JsonProviderRow<'a>>,
    by_project: Vec<JsonProjectRow<'a>>,
    subagents: JsonSubagents<'a>,
    activity_rhythm: JsonActivityRhythm,
    daily_trends: Vec<JsonDailyTrendPoint<'a>>,
    heatmap: Vec<JsonDailyActivity<'a>>,
    tools: Vec<JsonToolRow<'a>>,
}

#[derive(Serialize)]
struct JsonRange {
    id: String,
    label: String,
    kind: &'static str,
}

#[derive(Serialize)]
struct JsonSummary<'a> {
    sessions: u64,
    turns: u64,
    error_turns: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    cache_hit_pct: Option<f64>,
    active_duration_ms: u64,
    avg_duration_ms: Option<f64>,
    avg_ttft_ms: Option<f64>,
    output_tps: Option<f64>,
    active_days: u64,
    current_streak_days: u64,
    longest_streak_days: u64,
    peak_day: Option<JsonPeakDay<'a>>,
    favorite_model: Option<JsonFavoriteModel<'a>>,
    cost_coverage: &'static str,
    cost_usd: Option<f64>,
    priced_turns: u64,
}

#[derive(Serialize)]
struct JsonPeakDay<'a> {
    date: &'a str,
    tokens: u64,
}

#[derive(Serialize)]
struct JsonFavoriteModel<'a> {
    model: &'a str,
    share_pct: f64,
}

#[derive(Serialize)]
struct JsonModelRow<'a> {
    model: &'a str,
    turns: u64,
    error_turns: u64,
    share_pct: f64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    cache_hit_pct: Option<f64>,
    output_tps: Option<f64>,
    avg_duration_ms: Option<f64>,
    avg_ttft_ms: Option<f64>,
    cost_coverage: &'static str,
    cost_usd: Option<f64>,
    priced_turns: u64,
}

#[derive(Serialize)]
struct JsonProviderRow<'a> {
    provider: &'a str,
    turns: u64,
    error_turns: u64,
    share_pct: f64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    cache_hit_pct: Option<f64>,
    output_tps: Option<f64>,
    avg_duration_ms: Option<f64>,
    cost_coverage: &'static str,
    cost_usd: Option<f64>,
    priced_turns: u64,
}

#[derive(Serialize)]
struct JsonProjectRow<'a> {
    project_root: Option<&'a str>,
    sessions: u64,
    turns: u64,
    error_turns: u64,
    share_pct: f64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    cache_hit_pct: Option<f64>,
    active_duration_ms: u64,
    cost_coverage: &'static str,
    cost_usd: Option<f64>,
    priced_turns: u64,
}

#[derive(Serialize)]
struct JsonSubagents<'a> {
    main: JsonSubagentBucket,
    subagent: JsonSubagentBucket,
    by_profile: Vec<JsonAgentProfileRow<'a>>,
}

#[derive(Serialize)]
struct JsonSubagentBucket {
    turns: u64,
    error_turns: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    active_duration_ms: u64,
    cost_coverage: &'static str,
    cost_usd: Option<f64>,
    priced_turns: u64,
}

#[derive(Serialize)]
struct JsonAgentProfileRow<'a> {
    agent_profile: Option<&'a str>,
    turns: u64,
    error_turns: u64,
    share_pct: f64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    cache_hit_pct: Option<f64>,
    active_duration_ms: u64,
    cost_coverage: &'static str,
    cost_usd: Option<f64>,
    priced_turns: u64,
}

#[derive(Serialize)]
struct JsonActivityRhythm {
    peak_hour: Option<u8>,
    peak_weekday: Option<u8>,
    by_hour: Vec<JsonHourlyActivity>,
    by_weekday: Vec<JsonWeekdayActivity>,
}

#[derive(Serialize)]
struct JsonHourlyActivity {
    hour: u8,
    turns: u64,
    tokens: u64,
}

#[derive(Serialize)]
struct JsonWeekdayActivity {
    weekday: u8,
    label: &'static str,
    turns: u64,
    tokens: u64,
}

#[derive(Serialize)]
struct JsonDailyTrendPoint<'a> {
    date: &'a str,
    turns: u64,
    error_turns: u64,
    sessions: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
    cost_usd: Option<f64>,
    cache_hit_pct: Option<f64>,
    avg_duration_ms: Option<f64>,
}

#[derive(Serialize)]
struct JsonDailyActivity<'a> {
    date: &'a str,
    value: u64,
    level: u8,
}

#[derive(Serialize)]
struct JsonToolRow<'a> {
    tool_name: &'a str,
    calls: u64,
    share_pct: f64,
    error_count: u64,
    error_pct: f64,
    avg_duration_ms: Option<f64>,
    max_duration_ms: Option<i64>,
    duration_samples: u64,
    avg_output_bytes: Option<f64>,
    output_bytes_samples: u64,
}

/// Renders a pretty-printed JSON analytics report (`schema_version = 1`) for `report` over
/// `range`.
pub fn render_json_report(range: StatsRange, report: &StatsReport, now_ms: i64) -> String {
    let usage = &report.usage;
    let (cost_coverage, cost_usd) = cost_coverage_json(usage.cost_coverage());

    let payload = JsonReport {
        schema_version: JSON_REPORT_SCHEMA_VERSION,
        generated_at: format_iso_timestamp(now_ms),
        range: JsonRange {
            id: range.filter_id().into_owned(),
            label: range.label().into_owned(),
            kind: range_kind(range),
        },
        summary: JsonSummary {
            sessions: usage.sessions,
            turns: usage.turns,
            error_turns: usage.error_turns,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            total_tokens: usage.total_tokens(),
            cache_hit_pct: finite_opt(usage.cache_hit_pct),
            active_duration_ms: usage.active_duration_ms,
            avg_duration_ms: finite_opt(usage.avg_duration_ms),
            avg_ttft_ms: finite_opt(usage.avg_ttft_ms),
            output_tps: finite_opt(usage.output_tps),
            active_days: range_active_days_count(&report.daily_trends),
            current_streak_days: report.current_streak_days,
            longest_streak_days: report.longest_streak_days,
            peak_day: report.peak_day.as_ref().map(|(date, tokens)| JsonPeakDay {
                date,
                tokens: *tokens,
            }),
            favorite_model: report.favorite_model.as_ref().map(|(model, share_pct)| {
                JsonFavoriteModel {
                    model,
                    share_pct: finite_f64(*share_pct),
                }
            }),
            cost_coverage,
            cost_usd,
            priced_turns: usage.priced_turns,
        },
        by_model: usage.by_model.iter().map(model_row).collect(),
        by_provider: report.by_provider.iter().map(provider_row).collect(),
        by_project: report.by_project.iter().map(project_row).collect(),
        subagents: subagents_json(&report.subagents),
        activity_rhythm: rhythm_json(&report.activity_rhythm),
        daily_trends: report.daily_trends.iter().map(trend_row).collect(),
        heatmap: report.heatmap.iter().map(heatmap_row).collect(),
        tools: report.tools.iter().map(tool_row).collect(),
    };

    let mut out =
        serde_json::to_string_pretty(&payload).expect("JsonReport serialization is infallible");
    out.push('\n');
    out
}

fn cost_coverage_json(coverage: CostCoverage) -> (&'static str, Option<f64>) {
    match coverage {
        CostCoverage::None => ("none", None),
        CostCoverage::Partial { cost_micros, .. } => ("partial", Some(micros_to_usd(cost_micros))),
        CostCoverage::Complete(cost_micros) => ("complete", Some(micros_to_usd(cost_micros))),
    }
}

fn micros_to_usd(cost_micros: i64) -> f64 {
    i64_to_f64(cost_micros) / 1_000_000.0
}

const fn range_kind(range: StatsRange) -> &'static str {
    match range {
        StatsRange::Day
        | StatsRange::Week
        | StatsRange::Month
        | StatsRange::Quarter
        | StatsRange::All => "rolling",
        StatsRange::CalendarMonth { .. } => "calendar_month",
        StatsRange::CalendarYear { .. } => "calendar_year",
        StatsRange::Custom { .. } => "custom",
    }
}

fn finite_opt(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

fn finite_f64(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

fn model_row(row: &ModelUsageSummary) -> JsonModelRow<'_> {
    let (cost_coverage, cost_usd) = cost_coverage_json(row.cost_coverage());
    JsonModelRow {
        model: &row.model,
        turns: row.turns,
        error_turns: row.error_turns,
        share_pct: finite_f64(row.share_pct),
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        cache_read_tokens: row.cache_read_tokens,
        cache_write_tokens: row.cache_write_tokens,
        total_tokens: row.total_tokens(),
        cache_hit_pct: finite_opt(row.cache_hit_pct),
        output_tps: finite_opt(row.output_tps),
        avg_duration_ms: finite_opt(row.avg_duration_ms),
        avg_ttft_ms: finite_opt(row.avg_ttft_ms),
        cost_coverage,
        cost_usd,
        priced_turns: row.priced_turns,
    }
}

fn provider_row(row: &ProviderUsageSummary) -> JsonProviderRow<'_> {
    let (cost_coverage, cost_usd) = cost_coverage_json(row.cost_coverage());
    JsonProviderRow {
        provider: &row.provider,
        turns: row.turns,
        error_turns: row.error_turns,
        share_pct: finite_f64(row.share_pct),
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        cache_read_tokens: row.cache_read_tokens,
        cache_write_tokens: row.cache_write_tokens,
        total_tokens: row.total_tokens(),
        cache_hit_pct: finite_opt(row.cache_hit_pct),
        output_tps: finite_opt(row.output_tps),
        avg_duration_ms: finite_opt(row.avg_duration_ms),
        cost_coverage,
        cost_usd,
        priced_turns: row.priced_turns,
    }
}

fn project_row(row: &ProjectUsageSummary) -> JsonProjectRow<'_> {
    let (cost_coverage, cost_usd) = cost_coverage_json(row.cost_coverage());
    JsonProjectRow {
        project_root: row.project_root.as_deref(),
        sessions: row.sessions,
        turns: row.turns,
        error_turns: row.error_turns,
        share_pct: finite_f64(row.share_pct),
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        cache_read_tokens: row.cache_read_tokens,
        cache_write_tokens: row.cache_write_tokens,
        total_tokens: row.total_tokens(),
        cache_hit_pct: finite_opt(row.cache_hit_pct),
        active_duration_ms: row.active_duration_ms,
        cost_coverage,
        cost_usd,
        priced_turns: row.priced_turns,
    }
}

fn subagents_json(subagents: &SubagentSummary) -> JsonSubagents<'_> {
    JsonSubagents {
        main: subagent_bucket(&subagents.main),
        subagent: subagent_bucket(&subagents.subagent),
        by_profile: subagents.by_profile.iter().map(profile_row).collect(),
    }
}

fn subagent_bucket(bucket: &SubagentBucket) -> JsonSubagentBucket {
    let (cost_coverage, cost_usd) = cost_coverage_json(bucket.cost_coverage());
    JsonSubagentBucket {
        turns: bucket.turns,
        error_turns: bucket.error_turns,
        input_tokens: bucket.input_tokens,
        output_tokens: bucket.output_tokens,
        cache_read_tokens: bucket.cache_read_tokens,
        cache_write_tokens: bucket.cache_write_tokens,
        total_tokens: bucket.total_tokens(),
        active_duration_ms: bucket.active_duration_ms,
        cost_coverage,
        cost_usd,
        priced_turns: bucket.priced_turns,
    }
}

fn profile_row(row: &AgentProfileUsageSummary) -> JsonAgentProfileRow<'_> {
    let (cost_coverage, cost_usd) = cost_coverage_json(row.cost_coverage());
    JsonAgentProfileRow {
        agent_profile: row.agent_profile.as_deref(),
        turns: row.turns,
        error_turns: row.error_turns,
        share_pct: finite_f64(row.share_pct),
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        cache_read_tokens: row.cache_read_tokens,
        cache_write_tokens: row.cache_write_tokens,
        total_tokens: row.total_tokens(),
        cache_hit_pct: finite_opt(row.cache_hit_pct),
        active_duration_ms: row.active_duration_ms,
        cost_coverage,
        cost_usd,
        priced_turns: row.priced_turns,
    }
}

fn rhythm_json(rhythm: &ActivityRhythm) -> JsonActivityRhythm {
    JsonActivityRhythm {
        peak_hour: rhythm.peak_hour,
        peak_weekday: rhythm.peak_weekday,
        by_hour: rhythm
            .by_hour
            .iter()
            .map(|entry: &HourlyActivity| JsonHourlyActivity {
                hour: entry.hour,
                turns: entry.turns,
                tokens: entry.tokens,
            })
            .collect(),
        by_weekday: rhythm
            .by_weekday
            .iter()
            .map(|entry: &WeekdayActivity| JsonWeekdayActivity {
                weekday: entry.weekday,
                label: format_weekday(entry.weekday),
                turns: entry.turns,
                tokens: entry.tokens,
            })
            .collect(),
    }
}

fn trend_row(point: &DailyTrendPoint) -> JsonDailyTrendPoint<'_> {
    JsonDailyTrendPoint {
        date: &point.date,
        turns: point.turns,
        error_turns: point.error_turns,
        sessions: point.sessions,
        input_tokens: point.input_tokens,
        output_tokens: point.output_tokens,
        cache_read_tokens: point.cache_read_tokens,
        cache_write_tokens: point.cache_write_tokens,
        reasoning_tokens: point.reasoning_tokens,
        total_tokens: point.total_tokens(),
        cost_usd: point.cost_micros.map(micros_to_usd),
        cache_hit_pct: finite_opt(point.cache_hit_pct),
        avg_duration_ms: finite_opt(point.avg_duration_ms),
    }
}

fn heatmap_row(day: &DailyActivity) -> JsonDailyActivity<'_> {
    JsonDailyActivity {
        date: &day.date,
        value: day.value,
        level: day.level,
    }
}

fn tool_row(tool: &ToolUsageSummary) -> JsonToolRow<'_> {
    JsonToolRow {
        tool_name: &tool.tool_name,
        calls: tool.calls,
        share_pct: finite_f64(tool.share_pct),
        error_count: tool.error_count,
        error_pct: finite_f64(tool.error_pct),
        avg_duration_ms: finite_opt(tool.avg_duration_ms),
        max_duration_ms: tool.max_duration_ms,
        duration_samples: tool.duration_samples,
        avg_output_bytes: finite_opt(tool.avg_output_bytes),
        output_bytes_samples: tool.output_bytes_samples,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use serde_json::Value;
    use tempfile::TempDir;

    use super::{
        ReportFormat, render_json_report, report_filename, resolve_report_dir, write_report_file,
    };
    use crate::db::{DailyActivity, StatsRange, StatsReport};
    use crate::test_support::sample_stats_report;

    #[test]
    fn report_format_parses_case_insensitively_and_reports_extensions() {
        for (raw, expected, ext) in [
            ("html", ReportFormat::Html, "html"),
            ("HTML", ReportFormat::Html, "html"),
            ("json", ReportFormat::Json, "json"),
            ("Json", ReportFormat::Json, "json"),
            ("md", ReportFormat::Markdown, "md"),
            ("MD", ReportFormat::Markdown, "md"),
            ("markdown", ReportFormat::Markdown, "md"),
            ("Markdown", ReportFormat::Markdown, "md"),
        ] {
            let parsed = ReportFormat::parse(raw).expect("format should parse");
            assert_eq!(parsed, expected, "raw={raw}");
            assert_eq!(parsed.extension(), ext, "raw={raw}");
        }

        let err = ReportFormat::parse("csv").expect_err("unsupported format should error");
        assert!(err.contains("expected html, json, or md"));
    }

    #[test]
    fn resolve_report_dir_prefers_config_and_ignores_empty() {
        let configured = Path::new("/tmp/custom-ox-reports");
        assert_eq!(
            resolve_report_dir(Some(configured)).as_deref(),
            Some(configured)
        );
        assert_eq!(
            resolve_report_dir(Some(Path::new(""))),
            resolve_report_dir(None)
        );
    }

    #[test]
    fn write_report_file_enforces_private_permissions_and_returns_absolute_path() {
        let dir = TempDir::new().expect("tempdir");
        let report_dir = dir.path().join("private-reports");
        let filename = report_filename(StatsRange::Month, ReportFormat::Json, 1_750_000_000_000);
        assert_eq!(filename, "stats-report-30d-20250615-150640.json");

        let written =
            write_report_file(&report_dir, &filename, br#"{"ok":true}"#).expect("write report");
        assert!(written.is_absolute());
        assert_eq!(
            fs::read_to_string(&written).expect("read written file"),
            r#"{"ok":true}"#
        );

        let dir_mode = fs::metadata(&report_dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&written)
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    #[test]
    fn render_json_report_round_trips_populated_metrics_and_range_kinds() {
        let report = sample_stats_report();
        let json_str = render_json_report(
            StatsRange::CalendarMonth {
                year: 2026,
                month: 4,
            },
            &report,
            1_750_000_000_000,
        );
        let value: Value = serde_json::from_str(&json_str).expect("valid JSON");

        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["generated_at"], "2025-06-15T15:06:40Z");
        assert_eq!(value["range"]["id"], "2026-04");
        assert_eq!(value["range"]["label"], "April 2026");
        assert_eq!(value["range"]["kind"], "calendar_month");

        assert_eq!(value["summary"]["sessions"], 4);
        assert_eq!(value["summary"]["turns"], 12);
        assert_eq!(value["summary"]["total_tokens"], 240_000);
        assert_eq!(value["summary"]["active_duration_ms"], 22_200);
        assert_eq!(value["summary"]["active_days"], 2);
        assert_eq!(value["summary"]["current_streak_days"], 2);
        assert_eq!(value["summary"]["longest_streak_days"], 5);
        assert_eq!(value["summary"]["peak_day"]["date"], "2026-12-01");
        assert_eq!(value["summary"]["peak_day"]["tokens"], 145_000);
        assert_eq!(value["summary"]["favorite_model"]["model"], "test-model");
        assert_eq!(value["summary"]["cost_coverage"], "complete");
        assert_eq!(value["summary"]["cost_usd"], 1.25);

        assert_eq!(value["by_model"][0]["model"], "test-model");
        assert_eq!(value["by_model"][0]["total_tokens"], 240_000);
        assert_eq!(value["by_provider"][0]["provider"], "test-provider");
        assert_eq!(
            value["by_project"][0]["project_root"],
            "/workspace/work/api"
        );
        assert_eq!(value["subagents"]["main"]["turns"], 9);
        assert_eq!(value["subagents"]["subagent"]["turns"], 3);
        assert_eq!(
            value["subagents"]["by_profile"][0]["agent_profile"],
            "reviewer"
        );
        assert_eq!(value["activity_rhythm"]["peak_hour"], 14);
        assert_eq!(value["activity_rhythm"]["peak_weekday"], 1);
        assert_eq!(value["activity_rhythm"]["by_weekday"][1]["label"], "Tue");
        assert_eq!(value["daily_trends"].as_array().map(Vec::len), Some(2));
        assert_eq!(value["heatmap"][0]["date"], "2026-12-01");
        assert_eq!(value["tools"][0]["tool_name"], "bash");

        for (range, expected_kind) in [
            (StatsRange::Month, "rolling"),
            (StatsRange::CalendarYear { year: 2026 }, "calendar_year"),
            (
                StatsRange::Custom {
                    start: jiff::civil::date(2026, 4, 1),
                    end: jiff::civil::date(2026, 4, 30),
                },
                "custom",
            ),
        ] {
            let rendered = render_json_report(range, &StatsReport::default(), 0);
            let parsed: Value = serde_json::from_str(&rendered).expect("valid JSON");
            assert_eq!(parsed["range"]["kind"], expected_kind);
        }
    }

    #[test]
    fn render_json_report_handles_partial_cost_non_finite_floats_and_range_active_days() {
        let mut report = sample_stats_report();
        report.usage.priced_turns = 6;
        report.usage.cost_micros = Some(500_000);
        report.usage.cache_hit_pct = Some(f64::NAN);
        report.usage.output_tps = Some(f64::INFINITY);
        report.favorite_model = Some(("test-model".to_owned(), f64::NAN));
        report.heatmap = vec![
            DailyActivity {
                date: "2026-11-01".to_owned(),
                value: 10_000,
                level: 2,
            },
            DailyActivity {
                date: "2026-11-02".to_owned(),
                value: 20_000,
                level: 3,
            },
            DailyActivity {
                date: "2026-11-03".to_owned(),
                value: 30_000,
                level: 4,
            },
        ];
        report.daily_trends.clear();

        let rendered = render_json_report(StatsRange::Day, &report, 0);
        let value: Value = serde_json::from_str(&rendered).expect("valid JSON");

        assert_eq!(value["summary"]["cost_coverage"], "partial");
        assert_eq!(value["summary"]["cost_usd"], 0.5);
        assert!(value["summary"]["cache_hit_pct"].is_null());
        assert!(value["summary"]["output_tps"].is_null());
        assert_eq!(value["summary"]["favorite_model"]["share_pct"], 0.0);
        assert_eq!(
            value["summary"]["active_days"], 0,
            "summary.active_days must reflect daily_trends in range, not the 24-week heatmap"
        );
    }

    #[test]
    fn render_json_report_handles_empty_report() {
        let json_str = render_json_report(StatsRange::Day, &StatsReport::default(), 0);
        let value: Value = serde_json::from_str(&json_str).expect("valid JSON");

        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["summary"]["turns"], 0);
        assert_eq!(value["summary"]["total_tokens"], 0);
        assert_eq!(value["summary"]["cost_coverage"], "none");
        assert!(value["summary"]["cost_usd"].is_null());
        assert!(value["summary"]["peak_day"].is_null());
        assert!(value["summary"]["favorite_model"].is_null());
        assert_eq!(value["by_model"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["by_provider"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["by_project"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            value["subagents"]["by_profile"].as_array().map(Vec::len),
            Some(0)
        );
        assert!(value["activity_rhythm"]["peak_hour"].is_null());
        assert!(value["activity_rhythm"]["peak_weekday"].is_null());
        assert_eq!(value["tools"].as_array().map(Vec::len), Some(0));
    }
}
