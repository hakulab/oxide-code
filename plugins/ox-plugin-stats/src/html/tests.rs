use super::render_html_report;
use crate::db::{
    ActivityRhythm, AgentProfileUsageSummary, DailyActivity, DailyTrendPoint, HourlyActivity,
    ModelUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsRange, StatsReport,
    ToolUsageSummary, WeekdayActivity,
};
use crate::test_support::sample_stats_report;

#[test]
fn render_html_report_is_self_contained_with_csp_and_ssr_markup() {
    let report = sample_stats_report();
    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);

    assert!(html.contains("<!DOCTYPE html>"));
    assert!(html.contains(
        r#"Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;""#
    ));
    let html_without_tailwind_banner = strip_tailwind_license_comment(&html);
    assert!(
        !html_without_tailwind_banner.contains("https://"),
        "report must not embed external https URLs"
    );
    assert!(
        !html.contains(r#"src="http"#),
        "report must not embed external script or media URLs"
    );
    assert!(
        !html.contains(r#"href="http"#),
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

    assert!(html.contains(r#"<span class="range-badge">Last 30 Days</span>"#));
    assert!(html.contains("<span>Window: Last 30 Days</span>"));
    assert!(html.contains("12 turns recorded"));
    assert!(html.contains("240.0K"));
    assert!(html.contains("$1.2500"));
    assert!(html.contains("80.0K cached / 10.0K write"));
    assert!(html.contains("Active time"));
    assert!(html.contains("22.2s"));
    assert!(html.contains("15,000"));
    assert!(html.contains(r#"data-heatmap="""#));
    assert!(html.contains(r#"data-heatmap-scroll="""#));
    assert!(html.contains(r#"id="heatmap-detail""#));
    assert!(html.contains(r#"data-detail="2026-12-01: 15,000 tokens (15.0K), intensity 3/4""#));
    assert!(html.contains(r#"title="2026-12-01: 15,000 tokens (15.0K), intensity 3/4""#));
    assert!(html.contains(r#"id="rhythm-hour-chart-title""#));
    assert!(html.contains(r#"id="rhythm-weekday-chart-title""#));
    assert!(html.contains(r#"fill="var(--accent)""#));
    assert!(html.contains(r#"fill="var(--heat-2)""#));
    assert!(html.contains("Across 2 days"));
    assert!(html.contains("38.5%"));
    assert!(html.contains(r#"id="tokens-chart-title""#));
    assert!(html.contains(r#"id="cost-chart-title""#));
    assert!(html.contains(r#"id="cache-chart-title""#));
    assert!(html.contains(r#"<details class="data-disclosure">"#));
    assert!(html.contains(r#"data-sortable="""#));
    assert!(html.contains(">test-model</th>"));
    assert!(html.contains(">test-provider</th>"));
    assert!(html.contains(r#"title="/workspace/work/api""#));
    assert!(html.contains(">work/api</th>"));
    assert!(html.contains(">personal/api</th>"));
    assert!(html.contains(">(unattributed)</th>"));
    assert!(html.contains("Main agent"));
    assert!(html.contains(">reviewer</th>"));
    assert!(html.contains(">bash</th>"));
    assert!(html.contains("<tfoot>"));
}

#[test]
fn render_html_report_uses_calendar_aware_wrapped_and_monthly_headers() {
    let report = sample_stats_report();

    let year_html = render_html_report(
        StatsRange::CalendarYear { year: 2026 },
        &report,
        1_750_000_000_000,
    );
    assert!(year_html.contains("<title>oxide-code 2026 Wrapped</title>"));
    assert!(year_html.contains(r#"<h1 class="report-title">oxide-code 2026 Wrapped</h1>"#));
    assert!(year_html.contains(r#"<span class="range-badge">2026 Yearly Wrapped</span>"#));

    let month_html = render_html_report(
        StatsRange::CalendarMonth {
            year: 2026,
            month: 4,
        },
        &report,
        1_750_000_000_000,
    );
    assert!(month_html.contains("<title>oxide-code April 2026 Summary</title>"));
    assert!(month_html.contains(r#"<h1 class="report-title">oxide-code April 2026 Summary</h1>"#));
    assert!(month_html.contains(r#"<span class="range-badge">April 2026 Monthly Summary</span>"#));
}

#[test]
fn render_html_report_escapes_hostile_strings_and_blocks_template_injection() {
    let hostile =
        r#"</script><script>alert(1)</script><!--{{SCRIPT}}{{STYLES}}{{TITLE}}{{MAIN}}&"'"#;
    let escaped = "&lt;/script&gt;&lt;script&gt;alert(1)&lt;/script&gt;&lt;!--{{SCRIPT}}{{STYLES}}{{TITLE}}{{MAIN}}&amp;&quot;'";
    let mut report = sample_stats_report();
    report.usage.by_model[0].model = hostile.to_owned();
    report.by_provider[0].provider = hostile.to_owned();
    report.by_project[0].project_root = Some(format!("/workspace/{hostile}"));
    report.subagents.by_profile[0].agent_profile = Some(hostile.to_owned());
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
    assert!(html.contains(escaped));
    assert!(
        html.contains(&format!(r#"data-sort-value="{escaped}""#)),
        "hostile strings must be escaped inside HTML attributes"
    );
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
    let mut report = sample_stats_report();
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
            priced_turns: 0,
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
            priced_turns: 10,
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
        html.contains(r#"<td class="num">--</td>"#),
        "missing numeric cells must omit data-sort-value"
    );
}

#[test]
fn render_html_report_formats_partial_cost_coverage_in_kpis_and_models_table() {
    let mut partial_zero = sample_stats_report();
    partial_zero.usage.turns = 3;
    partial_zero.usage.priced_turns = 1;
    partial_zero.usage.cost_micros = Some(0);
    partial_zero.usage.by_model[0].turns = 3;
    partial_zero.usage.by_model[0].priced_turns = 1;
    partial_zero.usage.by_model[0].cost_micros = Some(0);

    let zero_html = render_html_report(StatsRange::Month, &partial_zero, 1_750_000_000_000);
    assert!(zero_html.contains("Unpriced turns"));
    assert!(zero_html.contains(r#"<td class="num">--</td>"#));
    assert!(!zero_html.contains(r#"data-sort-value="0">$0.0000"#));

    let mut partial_nonzero = sample_stats_report();
    partial_nonzero.usage.turns = 4;
    partial_nonzero.usage.priced_turns = 2;
    partial_nonzero.usage.cost_micros = Some(125_000);
    partial_nonzero.usage.by_model[0].turns = 4;
    partial_nonzero.usage.by_model[0].priced_turns = 2;
    partial_nonzero.usage.by_model[0].cost_micros = Some(125_000);

    let partial_html = render_html_report(StatsRange::Month, &partial_nonzero, 1_750_000_000_000);
    assert!(partial_html.contains("2 / 4 turns priced"));
    assert!(partial_html.contains(r#"data-sort-value="125000">~$0.1250</td>"#));
}

#[test]
fn render_html_report_handles_empty_single_point_zero_cost_and_long_series() {
    let empty_html = render_html_report(StatsRange::Day, &StatsReport::default(), 0);
    assert!(empty_html.contains("Last 24 Hours"));
    assert!(empty_html.contains("No daily activity recorded yet."));
    assert!(empty_html.contains("No hourly activity recorded in this timeframe."));
    assert!(empty_html.contains("No weekday activity recorded in this timeframe."));
    assert!(empty_html.contains("No daily token activity recorded in this timeframe."));
    assert!(empty_html.contains("No model usage recorded for this period."));
    assert!(empty_html.contains("No provider usage recorded for this period."));
    assert!(empty_html.contains("No project usage recorded for this period."));
    assert!(empty_html.contains("No turn attribution recorded for this period."));
    assert!(empty_html.contains("No tool calls recorded for this period."));
    assert_no_invalid_svg_floats(&empty_html);

    let zero_heatmap = StatsReport {
        heatmap: vec![DailyActivity {
            date: "2026-12-01".to_owned(),
            value: 0,
            level: 0,
        }],
        ..StatsReport::default()
    };
    let zero_heatmap_html = render_html_report(StatsRange::Day, &zero_heatmap, 0);
    assert!(zero_heatmap_html.contains("No daily activity recorded yet."));
    assert!(!zero_heatmap_html.contains(r#"data-heatmap="""#));

    let mut single_point = sample_stats_report();
    single_point.daily_trends.truncate(1);
    let single_html = render_html_report(StatsRange::Day, &single_point, 1_750_000_000_000);
    assert!(single_html.contains(r#"id="cost-chart-title""#));
    assert!(single_html.contains(r#"cx="210.0""#));
    assert!(
        !single_html.contains("<path"),
        "single-point line charts must not emit a polyline path"
    );
    assert_no_invalid_svg_floats(&single_html);

    let mut zero_cost = sample_stats_report();
    for point in &mut zero_cost.daily_trends {
        point.cost_micros = Some(0);
    }
    let zero_cost_html = render_html_report(StatsRange::Week, &zero_cost, 1_750_000_000_000);
    assert!(zero_cost_html.contains("$0.0001"));
    assert!(zero_cost_html.contains("$0.0000"));
    assert_no_invalid_svg_floats(&zero_cost_html);

    let mut long_series = sample_stats_report();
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
    assert!(long_html.contains(r#"r="2.5""#));
    assert_no_invalid_svg_floats(&long_html);
}

#[test]
fn render_html_report_handles_turn_only_rhythm() {
    let mut report = sample_stats_report();
    report.activity_rhythm = ActivityRhythm {
        by_hour: vec![
            HourlyActivity {
                hour: 9,
                turns: 2,
                tokens: 0,
            },
            HourlyActivity {
                hour: 15,
                turns: 5,
                tokens: 0,
            },
        ],
        by_weekday: vec![
            WeekdayActivity {
                weekday: 0,
                turns: 3,
                tokens: 0,
            },
            WeekdayActivity {
                weekday: 4,
                turns: 4,
                tokens: 0,
            },
        ],
        peak_hour: Some(15),
        peak_weekday: Some(4),
    };

    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);
    assert!(html.contains(r#"fill="var(--accent)""#));
    assert!(html.contains(r#"fill="var(--heat-2)""#));
    assert_no_invalid_svg_floats(&html);
}

#[test]
fn render_html_report_presorts_providers_and_projects() {
    let mut report = sample_stats_report();
    report.by_provider = vec![
        ProviderUsageSummary {
            provider: "small-provider".to_owned(),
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
            cost_micros: None,
            priced_turns: 0,
        },
        ProviderUsageSummary {
            provider: "large-provider".to_owned(),
            turns: 10,
            error_turns: 1,
            share_pct: 80.0,
            input_tokens: 50_000,
            output_tokens: 10_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            output_tps: None,
            avg_duration_ms: None,
            cost_micros: None,
            priced_turns: 0,
        },
    ];
    report.by_project = vec![
        ProjectUsageSummary {
            project_root: Some("/workspace/small-proj".to_owned()),
            sessions: 1,
            turns: 1,
            error_turns: 0,
            share_pct: 10.0,
            input_tokens: 500,
            output_tokens: 100,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            active_duration_ms: 1_000,
            cost_micros: None,
            priced_turns: 0,
        },
        ProjectUsageSummary {
            project_root: Some("/workspace/large-proj".to_owned()),
            sessions: 3,
            turns: 9,
            error_turns: 0,
            share_pct: 90.0,
            input_tokens: 40_000,
            output_tokens: 10_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            active_duration_ms: 9_000,
            cost_micros: None,
            priced_turns: 0,
        },
    ];

    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);
    assert!(
        html.find(">large-provider</th>")
            .expect("large-provider row")
            < html
                .find(">small-provider</th>")
                .expect("small-provider row"),
        "providers must be pre-sorted by total_tokens desc"
    );
    assert!(
        html.find(">large-proj</th>").expect("large-proj row")
            < html.find(">small-proj</th>").expect("small-proj row"),
        "projects must be pre-sorted by total_tokens desc"
    );
}

#[test]
fn render_html_report_handles_subagent_profiles_and_footer_cache_hit() {
    let mut report = sample_stats_report();
    report.subagents.by_profile = vec![
        AgentProfileUsageSummary {
            agent_profile: None,
            turns: 1,
            error_turns: 0,
            share_pct: 25.0,
            input_tokens: 5_000,
            output_tokens: 1_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            active_duration_ms: 1_000,
            cost_micros: None,
            priced_turns: 0,
        },
        AgentProfileUsageSummary {
            agent_profile: Some("explorer".to_owned()),
            turns: 2,
            error_turns: 0,
            share_pct: 75.0,
            input_tokens: 25_000,
            output_tokens: 7_000,
            cache_read_tokens: 20_000,
            cache_write_tokens: 2_000,
            cache_hit_pct: Some(42.6),
            active_duration_ms: 5_000,
            cost_micros: Some(300_000),
            priced_turns: 2,
        },
    ];

    let html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);
    assert!(
        html.find(">explorer</th>").expect("explorer row")
            < html.find(">(default)</th>").expect("(default) row"),
        "subagent profiles must be pre-sorted by total_tokens desc with None labeled (default)"
    );
    let subagents_section = html
        .split(r#"id="subagents-heading""#)
        .nth(1)
        .expect("subagents section");
    let tfoot = subagents_section
        .split("<tfoot>")
        .nth(1)
        .expect("subagents tfoot");
    assert!(
        tfoot.contains(">38.5%</td>"),
        "subagents footer must compute cache hit rate from subagent bucket totals"
    );

    report.subagents.by_profile.clear();
    let main_only_html = render_html_report(StatsRange::Month, &report, 1_750_000_000_000);
    assert!(main_only_html.contains("Main agent"));
    assert!(main_only_html.contains("No subagent profile turns recorded for this period."));
}

fn assert_no_invalid_svg_floats(html: &str) {
    assert!(!html.contains("NaN"), "rendered HTML must not contain NaN");
    for marker in [r#""inf""#, r#""-inf""#, "Infinity"] {
        assert!(
            !html.contains(marker),
            "rendered HTML must not contain {marker}"
        );
    }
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
