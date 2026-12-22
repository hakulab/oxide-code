use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use tempfile::TempDir;

use super::{render_html_report, report_filename, resolve_report_dir, write_html_report};
use crate::db::{
    DailyActivity, DailyTrendPoint, ModelUsageSummary, StatsRange, StatsReport, ToolUsageSummary,
    UsageSummary,
};
use crate::format::{format_cost_usd, format_int, format_tokens};

#[test]
fn render_html_report_is_self_contained_with_csp_and_ssr_markup() {
    let report = sample_report();
    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);

    assert!(html.contains("<!doctype html>"));
    assert!(html.contains(
        "Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;\""
    ));
    let html_without_tailwind_banner = strip_tailwind_license_comment(&html);
    assert!(
        !html_without_tailwind_banner.contains("https://"),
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
    assert!(
        !html.contains("<noscript>"),
        "static HTML report must not include a noscript warning banner"
    );
    assert!(
        !html.contains("report-data"),
        "static HTML report must not embed a raw JSON #report-data payload"
    );

    assert!(html.contains("<span class=\"range-badge\">Last 30 Days</span>"));
    assert!(html.contains("Window: Last 30 Days (30d)"));
    assert!(html.contains("12 turns recorded"));
    assert!(html.contains("data-heatmap=\"\""));
    assert!(html.contains("data-heatmap-scroll=\"\""));
    assert!(html.contains("id=\"heatmap-detail\""));
    assert!(html.contains("data-detail=\"2026-12-01: 15,000 tokens (15.0K), intensity 3/4\""));
    assert!(html.contains("title=\"2026-12-01: 15,000 tokens (15.0K), intensity 3/4\""));
    assert!(html.contains("id=\"tokens-chart-title\""));
    assert!(html.contains("id=\"cost-chart-title\""));
    assert!(html.contains("id=\"cache-chart-title\""));
    assert!(html.contains("<details class=\"data-disclosure\">"));
    assert!(html.contains("data-sortable=\"\""));
    assert!(html.contains(">test-model</th>"));
    assert!(html.contains(">bash</th>"));
    assert!(html.contains("<tfoot>"));
}

#[test]
fn render_html_report_escapes_hostile_strings_and_blocks_template_injection() {
    let hostile = "</script><script>alert(1)</script><!--{{SCRIPT}}{{STYLES}}{{TITLE}}{{MAIN}}&\"'";
    let mut report = sample_report();
    report.usage.by_model[0].model = hostile.to_owned();
    report.tools[0].tool_name = hostile.to_owned();

    let html = render_html_report(StatsRange::Week, &report, 1_750_000_000_000);

    assert!(
        !html.contains("<script>alert(1)</script>"),
        "unescaped script tag must never appear in HTML"
    );
    assert!(
        !html.contains("<!--{{SCRIPT}}"),
        "unescaped HTML comment must never appear in HTML"
    );
    assert!(html.contains(
        "&lt;/script&gt;&lt;script&gt;alert(1)&lt;/script&gt;&lt;!--{{SCRIPT}}{{STYLES}}{{TITLE}}{{MAIN}}&amp;&quot;&#39;"
    ));
    assert_eq!(
        html.matches("<script>").count(),
        1,
        "only the single inline progressive-enhancement script tag may exist"
    );
    assert_eq!(
        html.matches("</script>").count(),
        1,
        "only one closing script tag may exist"
    );
}

#[test]
fn render_html_report_presorts_models_and_tools_and_omits_null_sort_values() {
    let mut report = sample_report();
    report.usage.by_model = vec![
        ModelUsageSummary {
            model: "small-model".to_owned(),
            turns: 2,
            error_turns: 0,
            share_pct: 20.0,
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            output_tps: None,
            avg_duration_ms: None,
            avg_ttft_ms: None,
            cost_micros: None,
        },
        ModelUsageSummary {
            model: "large-model".to_owned(),
            turns: 10,
            error_turns: 1,
            share_pct: 80.0,
            input_tokens: 50_000,
            output_tokens: 10_000,
            cache_read_tokens: 20_000,
            cache_write_tokens: 5_000,
            cache_hit_pct: Some(26.7),
            output_tps: Some(42.0),
            avg_duration_ms: Some(1_200.0),
            avg_ttft_ms: Some(250.0),
            cost_micros: Some(500_000),
        },
    ];
    report.tools = vec![
        ToolUsageSummary {
            tool_name: "read".to_owned(),
            calls: 3,
            share_pct: 25.0,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: None,
            max_duration_ms: None,
            duration_samples: 0,
            avg_output_bytes: None,
            output_bytes_samples: 0,
        },
        ToolUsageSummary {
            tool_name: "bash".to_owned(),
            calls: 9,
            share_pct: 75.0,
            error_count: 1,
            error_pct: 11.1,
            avg_duration_ms: Some(1_500.0),
            max_duration_ms: Some(4_000),
            duration_samples: 9,
            avg_output_bytes: Some(1_024.0),
            output_bytes_samples: 9,
        },
    ];

    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);

    let large_pos = html.find(">large-model</th>").expect("large-model row");
    let small_pos = html.find(">small-model</th>").expect("small-model row");
    assert!(
        large_pos < small_pos,
        "models must be pre-sorted by total_tokens desc"
    );

    let bash_pos = html.find(">bash</th>").expect("bash row");
    let read_pos = html.find(">read</th>").expect("read row");
    assert!(
        bash_pos < read_pos,
        "tools must be pre-sorted by calls desc"
    );

    assert!(
        html.contains("<td class=\"num\">--</td>"),
        "missing numeric cells must omit data-sort-value"
    );
}

#[test]
fn render_html_report_handles_empty_single_point_and_long_series() {
    let empty_html = render_html_report(StatsRange::Day, &StatsReport::default(), 0);
    assert!(empty_html.contains("Last 24 Hours"));
    assert!(empty_html.contains("No daily activity recorded yet."));
    assert!(empty_html.contains("No daily token activity recorded in this timeframe."));
    assert!(empty_html.contains("No model usage recorded for this period."));
    assert!(empty_html.contains("No tool calls recorded for this period."));

    let mut single_point = sample_report();
    single_point.daily_trends.truncate(1);
    let single_html = render_html_report(StatsRange::Day, &single_point, 1_750_000_000_000);
    assert!(single_html.contains("id=\"cost-chart-title\""));
    assert!(single_html.contains("<circle"));

    let mut long_series = sample_report();
    long_series.daily_trends = (0..90)
        .map(|day| DailyTrendPoint {
            date: format!("2026-01-{:02}", (day % 28) + 1),
            turns: 4,
            error_turns: 0,
            sessions: 1,
            input_tokens: 10_000,
            output_tokens: 2_000,
            cache_read_tokens: 5_000,
            cache_write_tokens: 1_000,
            reasoning_tokens: 0,
            cost_micros: Some(100_000),
            cache_hit_pct: Some(31.2),
            avg_duration_ms: Some(900.0),
        })
        .collect();
    let long_html = render_html_report(StatsRange::All, &long_series, 1_750_000_000_000);
    assert!(long_html.contains("across 90 days."));
    assert!(long_html.contains("r=\"2.5\""));
}

#[test]
fn html_values_match_shared_formatters() {
    let report = sample_report();
    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);

    assert!(html.contains(&format_tokens(report.usage.total_tokens())));
    assert!(html.contains(&format_cost_usd(
        report.usage.cost_micros.expect("sample cost")
    )));
    assert!(html.contains(&format_int(report.heatmap[0].value)));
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

fn strip_tailwind_license_comment(html: &str) -> String {
    let mut out = html.to_owned();
    while let Some(start) = out.find("/*! tailwindcss") {
        let Some(rel_end) = out[start..].find("*/") else {
            break;
        };
        out.replace_range(start..start + rel_end + 2, "");
    }
    out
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
