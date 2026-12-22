//! Self-contained, zero-CDN HTML analytics report renderer and private file writer.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::tz::Offset;
use ox_sys::{fs as ox_fs, xdg};
use serde::Serialize;

use crate::db::{StatsRange, StatsReport, u64_to_f64};
use crate::report::{format_duration_ms, format_pct};

const OX_STATS_REPORT_DIR_ENV: &str = "OX_STATS_REPORT_DIR";
const REPORT_HTML_TEMPLATE: &str = include_str!("../assets/report.html");
const REPORT_CSS: &str = include_str!("../assets/report.css");
const REPORT_JS: &str = include_str!("../assets/report.js");

/// Returns the default directory for generated HTML reports (`$XDG_STATE_HOME/ox/reports`).
pub fn default_report_dir() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("reports"))
}

pub(crate) fn resolve_report_dir(config_report_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = config_report_dir
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os(OX_STATS_REPORT_DIR_ENV)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_report_dir()
}

pub(crate) fn report_filename(range: StatsRange, now_ms: i64) -> String {
    let stamp = format_filename_timestamp(now_ms);
    let filter_id = range.filter_id();
    format!("stats-report-{filter_id}-{stamp}.html")
}

pub(crate) fn write_html_report(
    report_dir: &Path,
    filename: &str,
    html: &str,
) -> io::Result<PathBuf> {
    ox_fs::ensure_private_dir(report_dir)?;
    let target = report_dir.join(filename);
    ox_fs::atomic_write_private(&target, html.as_bytes())?;
    match fs::canonicalize(&target) {
        Ok(canonical) => Ok(canonical),
        Err(_) if target.is_absolute() => Ok(target),
        Err(_) => std::env::current_dir().map(|cwd| cwd.join(&target)),
    }
}

/// Renders a self-contained single-file HTML analytics report for `report` over `range`.
pub fn render_html_report(range: StatsRange, report: &StatsReport, now_ms: i64) -> String {
    let payload = build_payload(range, report, now_ms);
    let raw_json =
        serde_json::to_string(&payload).expect("HtmlReportPayload serialization should never fail");
    let safe_json = escape_script_json(&raw_json);
    let title = format!("oxide-code Usage Analytics ({})", range.label());
    let escaped_title = escape_html(&title);

    REPORT_HTML_TEMPLATE
        .replace("{{TITLE}}", &escaped_title)
        .replace("{{STYLES}}", REPORT_CSS)
        .replace("{{DATA_JSON}}", &safe_json)
        .replace("{{SCRIPT}}", REPORT_JS)
}

#[derive(Debug, Serialize)]
struct HtmlReportPayload {
    generated_at: String,
    range_id: &'static str,
    range_label: &'static str,
    summary: SummaryPayload,
    highlights: Vec<HighlightItem>,
    heatmap: Vec<HeatmapDayPayload>,
    daily_trends: Vec<DailyTrendPayload>,
    models: Vec<ModelRowPayload>,
    tools: Vec<ToolRowPayload>,
}

#[derive(Debug, Serialize)]
struct SummaryPayload {
    sessions: u64,
    turns: u64,
    error_turns: u64,
    error_rate_pct: Option<f64>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    total_tokens: u64,
    cost_micros: Option<i64>,
    cache_hit_pct: Option<f64>,
    avg_duration_ms: Option<f64>,
    avg_ttft_ms: Option<f64>,
    output_tps: Option<f64>,
    current_streak_days: u64,
    longest_streak_days: u64,
    peak_day_date: Option<String>,
    peak_day_tokens: Option<u64>,
    favorite_model: Option<String>,
    favorite_model_share_pct: Option<f64>,
    total_tool_calls: u64,
    total_tool_errors: u64,
}

#[derive(Debug, Serialize)]
struct HighlightItem {
    severity: &'static str,
    category: &'static str,
    title: String,
    detail: String,
}

#[derive(Debug, Serialize)]
struct HeatmapDayPayload {
    date: String,
    value: u64,
    level: u8,
}

#[derive(Debug, Serialize)]
struct DailyTrendPayload {
    date: String,
    turns: u64,
    error_turns: u64,
    sessions: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
    cost_micros: Option<i64>,
    cache_hit_pct: Option<f64>,
    avg_duration_ms: Option<f64>,
}

#[derive(Debug, Serialize)]
struct ModelRowPayload {
    model: String,
    turns: u64,
    error_turns: u64,
    error_rate_pct: Option<f64>,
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
    cost_micros: Option<i64>,
}

#[derive(Debug, Serialize)]
struct ToolRowPayload {
    tool_name: String,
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

fn build_payload(range: StatsRange, report: &StatsReport, now_ms: i64) -> HtmlReportPayload {
    let error_rate_pct = if report.usage.turns > 0 {
        Some((u64_to_f64(report.usage.error_turns) / u64_to_f64(report.usage.turns)) * 100.0)
    } else {
        None
    };

    HtmlReportPayload {
        generated_at: format_display_timestamp(now_ms),
        range_id: range.filter_id(),
        range_label: range.label(),
        summary: build_summary_payload(report, error_rate_pct),
        highlights: derive_highlights(report, error_rate_pct),
        heatmap: report
            .heatmap
            .iter()
            .map(|day| HeatmapDayPayload {
                date: day.date.clone(),
                value: day.value,
                level: day.level,
            })
            .collect(),
        daily_trends: build_daily_trend_rows(report),
        models: build_model_rows(report),
        tools: build_tool_rows(report),
    }
}

fn build_summary_payload(report: &StatsReport, error_rate_pct: Option<f64>) -> SummaryPayload {
    let usage = &report.usage;
    let total_tool_calls = report
        .tools
        .iter()
        .fold(0u64, |acc, tool| acc.saturating_add(tool.calls));
    let total_tool_errors = report
        .tools
        .iter()
        .fold(0u64, |acc, tool| acc.saturating_add(tool.error_count));

    SummaryPayload {
        sessions: usage.sessions,
        turns: usage.turns,
        error_turns: usage.error_turns,
        error_rate_pct,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        total_tokens: usage.total_tokens(),
        cost_micros: usage.cost_micros,
        cache_hit_pct: usage.cache_hit_pct,
        avg_duration_ms: usage.avg_duration_ms,
        avg_ttft_ms: usage.avg_ttft_ms,
        output_tps: usage.output_tps,
        current_streak_days: report.current_streak_days,
        longest_streak_days: report.longest_streak_days,
        peak_day_date: report.peak_day.as_ref().map(|(date, _)| date.clone()),
        peak_day_tokens: report.peak_day.as_ref().map(|(_, tokens)| *tokens),
        favorite_model: report
            .favorite_model
            .as_ref()
            .map(|(model, _)| model.clone()),
        favorite_model_share_pct: report.favorite_model.as_ref().map(|(_, share)| *share),
        total_tool_calls,
        total_tool_errors,
    }
}

fn build_daily_trend_rows(report: &StatsReport) -> Vec<DailyTrendPayload> {
    report
        .daily_trends
        .iter()
        .map(|point| DailyTrendPayload {
            date: point.date.clone(),
            turns: point.turns,
            error_turns: point.error_turns,
            sessions: point.sessions,
            input_tokens: point.input_tokens,
            output_tokens: point.output_tokens,
            cache_read_tokens: point.cache_read_tokens,
            cache_write_tokens: point.cache_write_tokens,
            reasoning_tokens: point.reasoning_tokens,
            total_tokens: point
                .input_tokens
                .saturating_add(point.output_tokens)
                .saturating_add(point.cache_read_tokens)
                .saturating_add(point.cache_write_tokens),
            cost_micros: point.cost_micros,
            cache_hit_pct: point.cache_hit_pct,
            avg_duration_ms: point.avg_duration_ms,
        })
        .collect()
}

fn build_model_rows(report: &StatsReport) -> Vec<ModelRowPayload> {
    report
        .usage
        .by_model
        .iter()
        .map(|model| ModelRowPayload {
            model: model.model.clone(),
            turns: model.turns,
            error_turns: model.error_turns,
            error_rate_pct: if model.turns > 0 {
                Some((u64_to_f64(model.error_turns) / u64_to_f64(model.turns)) * 100.0)
            } else {
                None
            },
            share_pct: model.share_pct,
            input_tokens: model.input_tokens,
            output_tokens: model.output_tokens,
            cache_read_tokens: model.cache_read_tokens,
            cache_write_tokens: model.cache_write_tokens,
            total_tokens: model.total_tokens(),
            cache_hit_pct: model.cache_hit_pct,
            output_tps: model.output_tps,
            avg_duration_ms: model.avg_duration_ms,
            avg_ttft_ms: model.avg_ttft_ms,
            cost_micros: model.cost_micros,
        })
        .collect()
}

fn build_tool_rows(report: &StatsReport) -> Vec<ToolRowPayload> {
    report
        .tools
        .iter()
        .map(|tool| ToolRowPayload {
            tool_name: tool.tool_name.clone(),
            calls: tool.calls,
            share_pct: tool.share_pct,
            error_count: tool.error_count,
            error_pct: tool.error_pct,
            avg_duration_ms: tool.avg_duration_ms,
            max_duration_ms: tool.max_duration_ms,
            duration_samples: tool.duration_samples,
            avg_output_bytes: tool.avg_output_bytes,
            output_bytes_samples: tool.output_bytes_samples,
        })
        .collect()
}

fn derive_highlights(report: &StatsReport, error_rate_pct: Option<f64>) -> Vec<HighlightItem> {
    let mut items = Vec::new();
    push_turn_error_highlight(report, error_rate_pct, &mut items);
    push_tool_highlights(report, &mut items);
    push_latency_and_cache_highlights(report, &mut items);

    if items.is_empty() && report.usage.turns > 0 {
        items.push(HighlightItem {
            severity: "info",
            category: "Health",
            title: "Healthy usage window".to_owned(),
            detail: "No elevated error rates or latency anomalies detected in this window."
                .to_owned(),
        });
    }

    items
}

fn push_turn_error_highlight(
    report: &StatsReport,
    error_rate_pct: Option<f64>,
    items: &mut Vec<HighlightItem>,
) {
    let usage = &report.usage;
    if usage.error_turns == 0 {
        return;
    }
    let rate = error_rate_pct.unwrap_or(0.0);
    let severity = if rate >= 10.0 { "danger" } else { "warn" };
    items.push(HighlightItem {
        severity,
        category: "Reliability",
        title: format!("{} failed turns ({})", usage.error_turns, format_pct(rate)),
        detail: format!(
            "{} of {} recorded model turns ended in an error during this window.",
            usage.error_turns, usage.turns
        ),
    });
}

fn push_tool_highlights(report: &StatsReport, items: &mut Vec<HighlightItem>) {
    if let Some(tool) = report
        .tools
        .iter()
        .filter(|t| t.error_count > 0)
        .max_by(|a, b| {
            a.error_count
                .cmp(&b.error_count)
                .then_with(|| a.error_pct.total_cmp(&b.error_pct))
        })
    {
        let severity = if tool.error_pct >= 15.0 {
            "danger"
        } else {
            "warn"
        };
        items.push(HighlightItem {
            severity,
            category: "Tool Friction",
            title: format!(
                "{} had {} errors ({})",
                tool.tool_name,
                tool.error_count,
                format_pct(tool.error_pct)
            ),
            detail: format!(
                "Highest tool failure volume across {} invocations in this window.",
                tool.calls
            ),
        });
    }

    if let Some(slow_tool) = report
        .tools
        .iter()
        .filter(|t| t.avg_duration_ms.is_some())
        .max_by(|a, b| {
            a.avg_duration_ms
                .unwrap_or(0.0)
                .total_cmp(&b.avg_duration_ms.unwrap_or(0.0))
        })
    {
        let avg_ms = slow_tool.avg_duration_ms.unwrap_or(0.0);
        if avg_ms >= 2_000.0 || slow_tool.max_duration_ms.is_some_and(|max| max >= 10_000) {
            let max_note = slow_tool
                .max_duration_ms
                .map(|ms| format!(" (max {})", format_duration_ms(i64_to_f64(ms))))
                .unwrap_or_default();
            items.push(HighlightItem {
                severity: "warn",
                category: "Tool Latency",
                title: format!(
                    "{} averaged {}{}",
                    slow_tool.tool_name,
                    format_duration_ms(avg_ms),
                    max_note
                ),
                detail: format!(
                    "Slowest tool by mean duration across {} timed calls.",
                    slow_tool.duration_samples
                ),
            });
        }
    }
}

fn push_latency_and_cache_highlights(report: &StatsReport, items: &mut Vec<HighlightItem>) {
    let usage = &report.usage;

    if let Some(avg_ms) = usage.avg_duration_ms {
        let slow_turn = avg_ms >= 10_000.0 || usage.avg_ttft_ms.is_some_and(|ttft| ttft >= 2_000.0);
        if slow_turn {
            let ttft_note = usage
                .avg_ttft_ms
                .map(|ttft| format!(" with {} average TTFT", format_duration_ms(ttft)))
                .unwrap_or_default();
            items.push(HighlightItem {
                severity: "warn",
                category: "Latency",
                title: format!("Elevated turn latency ({})", format_duration_ms(avg_ms)),
                detail: format!(
                    "Average turn duration reached {}{}.",
                    format_duration_ms(avg_ms),
                    ttft_note
                ),
            });
        }
    }

    if let Some(hit_pct) = usage.cache_hit_pct {
        if hit_pct < 25.0 && usage.turns >= 5 {
            items.push(HighlightItem {
                severity: "warn",
                category: "Prompt Cache",
                title: format!("Low cache hit rate ({})", format_pct(hit_pct)),
                detail: "Fewer than a quarter of prompt tokens were served from provider cache."
                    .to_owned(),
            });
        } else if hit_pct >= 60.0 {
            items.push(HighlightItem {
                severity: "info",
                category: "Prompt Cache",
                title: format!("Strong cache hit rate ({})", format_pct(hit_pct)),
                detail: "Most prompt tokens were served from provider cache in this window."
                    .to_owned(),
            });
        }
    }
}

fn format_filename_timestamp(now_ms: i64) -> String {
    let dt = timestamp_to_datetime(now_ms);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn format_display_timestamp(now_ms: i64) -> String {
    let dt = timestamp_to_datetime(now_ms);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn timestamp_to_datetime(now_ms: i64) -> jiff::civil::DateTime {
    let ts = Timestamp::from_millisecond(now_ms).unwrap_or(Timestamp::UNIX_EPOCH);
    Offset::UTC.to_datetime(ts)
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn escape_script_json(raw_json: &str) -> String {
    let mut out = String::with_capacity(raw_json.len());
    for ch in raw_json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display durations tolerate f64 precision"
)]
fn i64_to_f64(value: i64) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use serde_json::Value;
    use tempfile::TempDir;

    use super::{render_html_report, report_filename, resolve_report_dir, write_html_report};
    use crate::db::{
        DailyActivity, DailyTrendPoint, ModelUsageSummary, StatsRange, StatsReport,
        ToolUsageSummary, UsageSummary,
    };

    #[test]
    fn render_html_report_is_self_contained_with_csp_and_valid_json_payload() {
        let report = sample_report();
        let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);

        assert!(html.contains("<!doctype html>"));
        assert!(html.contains(
            "Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;\""
        ));
        let html_without_license = html.replace(
            "/*! tailwindcss v4.3.5 | MIT License | https://tailwindcss.com */",
            "",
        );
        assert!(
            !html_without_license.contains("https://"),
            "report must not embed external https URLs"
        );
        assert!(
            !html.contains("src=\"http"),
            "report must not embed external script or media URLs"
        );
        assert!(
            !html.contains("href=\"http"),
            "report must not embed external stylesheet or link URLs"
        );
        assert!(
            !html.contains("url(http"),
            "report must not embed external CSS asset URLs"
        );
        assert!(
            !html.contains("innerHTML"),
            "report script must not use innerHTML"
        );

        let payload = extract_embedded_json(&html);
        assert_eq!(payload["range_id"], "30d");
        assert_eq!(payload["range_label"], "Last 30 Days");
        assert_eq!(payload["summary"]["turns"], 12);
        assert_eq!(payload["models"][0]["model"], "test-model");
        assert_eq!(payload["tools"][0]["tool_name"], "bash");
        assert_eq!(payload["daily_trends"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn render_html_report_escapes_script_injection_and_line_separators() {
        let hostile_model = "</script><script>alert(1)</script><!--\u{2028}\u{2029}&";
        let mut report = sample_report();
        report.usage.by_model[0].model = hostile_model.to_owned();
        report.tools[0].tool_name = hostile_model.to_owned();

        let html = render_html_report(StatsRange::Week, &report, 1_750_000_000_000);

        let start_marker = "<script id=\"report-data\" type=\"application/json\">";
        let start = html
            .find(start_marker)
            .expect("embedded JSON script tag should exist")
            + start_marker.len();
        let end = html[start..]
            .find("</script>")
            .expect("closing script tag should exist");
        let raw_block = &html[start..start + end];

        assert!(!raw_block.contains("</script>"));
        assert!(!raw_block.contains("<!--"));
        assert!(!raw_block.contains('\u{2028}'));
        assert!(!raw_block.contains('\u{2029}'));
        assert!(raw_block.contains("\\u003c/script\\u003e"));
        assert!(raw_block.contains("\\u2028"));
        assert!(raw_block.contains("\\u2029"));

        let payload: Value =
            serde_json::from_str(raw_block).expect("escaped JSON payload must parse");
        assert_eq!(payload["models"][0]["model"], hostile_model);
        assert_eq!(payload["tools"][0]["tool_name"], hostile_model);
    }

    #[test]
    fn render_html_report_handles_empty_default_report() {
        let html = render_html_report(StatsRange::Day, &StatsReport::default(), 0);
        let payload = extract_embedded_json(&html);
        assert_eq!(payload["range_id"], "24h");
        assert_eq!(payload["summary"]["turns"], 0);
        assert_eq!(payload["models"].as_array().map(Vec::len), Some(0));
        assert_eq!(payload["tools"].as_array().map(Vec::len), Some(0));
        assert_eq!(payload["daily_trends"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn write_html_report_enforces_private_permissions_and_returns_absolute_path() {
        let dir = TempDir::new().expect("tempdir");
        let report_dir = dir.path().join("private-reports");
        let filename = report_filename(StatsRange::Month, 1_750_000_000_000);
        assert!(filename.starts_with("stats-report-30d-"));
        assert_eq!(
            Path::new(&filename)
                .extension()
                .and_then(|ext| ext.to_str()),
            Some("html")
        );

        let written =
            write_html_report(&report_dir, &filename, "<html></html>").expect("write html report");
        assert!(written.is_absolute());
        assert_eq!(
            fs::read_to_string(&written).expect("read written html"),
            "<html></html>"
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

    fn extract_embedded_json(html: &str) -> Value {
        let start_marker = "<script id=\"report-data\" type=\"application/json\">";
        let start = html
            .find(start_marker)
            .expect("embedded JSON script tag should exist")
            + start_marker.len();
        let end = html[start..]
            .find("</script>")
            .expect("closing script tag should exist");
        serde_json::from_str(&html[start..start + end]).expect("embedded JSON should parse")
    }

    fn sample_report() -> StatsReport {
        StatsReport {
            usage: UsageSummary {
                sessions: 4,
                turns: 12,
                error_turns: 2,
                input_tokens: 120_000,
                output_tokens: 30_000,
                cache_read_tokens: 80_000,
                cache_write_tokens: 10_000,
                cache_hit_pct: Some(38.1),
                avg_duration_ms: Some(1_850.0),
                avg_ttft_ms: Some(320.0),
                output_tps: Some(45.2),
                cost_micros: Some(1_250_000),
                by_model: vec![ModelUsageSummary {
                    model: "test-model".to_owned(),
                    turns: 12,
                    error_turns: 2,
                    share_pct: 100.0,
                    input_tokens: 120_000,
                    output_tokens: 30_000,
                    cache_read_tokens: 80_000,
                    cache_write_tokens: 10_000,
                    cache_hit_pct: Some(38.1),
                    output_tps: Some(45.2),
                    avg_duration_ms: Some(1_850.0),
                    avg_ttft_ms: Some(320.0),
                    cost_micros: Some(1_250_000),
                }],
            },
            heatmap: vec![DailyActivity {
                date: "2026-12-01".to_owned(),
                value: 15_000,
                level: 3,
            }],
            daily_trends: vec![
                DailyTrendPoint {
                    date: "2026-11-30".to_owned(),
                    turns: 5,
                    error_turns: 1,
                    sessions: 2,
                    input_tokens: 50_000,
                    output_tokens: 10_000,
                    cache_read_tokens: 30_000,
                    cache_write_tokens: 5_000,
                    reasoning_tokens: 1_000,
                    cost_micros: Some(500_000),
                    cache_hit_pct: Some(35.3),
                    avg_duration_ms: Some(1_500.0),
                },
                DailyTrendPoint {
                    date: "2026-12-01".to_owned(),
                    turns: 7,
                    error_turns: 1,
                    sessions: 2,
                    input_tokens: 70_000,
                    output_tokens: 20_000,
                    cache_read_tokens: 50_000,
                    cache_write_tokens: 5_000,
                    reasoning_tokens: 2_000,
                    cost_micros: Some(750_000),
                    cache_hit_pct: Some(40.0),
                    avg_duration_ms: Some(2_100.0),
                },
            ],
            current_streak_days: 2,
            longest_streak_days: 5,
            peak_day: Some(("2026-12-01".to_owned(), 145_000)),
            favorite_model: Some(("test-model".to_owned(), 100.0)),
            tools: vec![ToolUsageSummary {
                tool_name: "bash".to_owned(),
                calls: 6,
                share_pct: 100.0,
                error_count: 1,
                error_pct: 16.7,
                avg_duration_ms: Some(2_400.0),
                max_duration_ms: Some(12_000),
                duration_samples: 6,
                avg_output_bytes: Some(2_048.0),
                output_bytes_samples: 6,
            }],
        }
    }
}
