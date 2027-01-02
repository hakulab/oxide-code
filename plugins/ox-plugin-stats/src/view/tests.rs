use ox_protocol::plugin::SessionContextSnapshot;
use ox_protocol::tui::{GlyphsInput, HitRegionAction, ThemeStyle};
use ox_tui_ansi::render_widget_to_ansi;
use ratatui::style::{Color, Modifier};
use ratatui::widgets::Paragraph;
use serde_json::json;
use unicode_width::UnicodeWidthStr as _;

use super::context::meter_threshold_line;
use super::theme::{
    ASCII_GLYPHS, Breakpoint, DrawCtx, RenderContext, StatsTheme, UNICODE_GLYPHS,
    resolve_theme_style,
};
use super::{StatsSort, StatsView, build_stats_view};
use crate::db::{
    ActivityRhythm, AgentProfileUsageSummary, DailyActivity, DailyTrendPoint, HourlyActivity,
    ModelUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsRange, StatsReport,
    SubagentBucket, SubagentSummary, ToolUsageSummary, UsageSummary, WeekdayActivity,
};

#[test]
fn render_context_parses_theme_and_falls_back_on_missing_fields() {
    let ctx = RenderContext::from_value(Some(&json!({
        "width": 84,
        "glyphs": { "ascii": true, "nerd": false },
        "theme": {
            "ok": { "fg": "green", "bold": true },
            "error": { "fg": "#ff0000" },
        },
    })));
    assert_eq!(ctx.width, 84);
    assert!(ctx.glyphs.ascii);
    assert_eq!(ctx.theme.ok.fg, Some(Color::Green));
    assert!(ctx.theme.ok.add_modifier.contains(Modifier::BOLD));
    assert_eq!(ctx.theme.error.fg, Some(Color::Rgb(255, 0, 0)));
    assert_eq!(ctx.theme.title, StatsTheme::default().title);
}

#[test]
fn resolve_theme_style_patches_fallback_without_dropping_colors() {
    let fallback = StatsTheme::default().title;
    let patched = resolve_theme_style(
        &ThemeStyle {
            bold: Some(false),
            italic: Some(true),
            ..ThemeStyle::default()
        },
        fallback,
    );
    assert_eq!(patched.fg, fallback.fg);
    assert!(!patched.add_modifier.contains(Modifier::BOLD));
    assert!(patched.add_modifier.contains(Modifier::ITALIC));
}

#[test]
fn build_stats_view_emits_seven_tabs_and_five_timeframe_filters() {
    let report = sample_report();
    let snapshot = sample_session_context(50_000, 200_000);
    let view = build_stats_view(
        StatsRange::Month,
        &report,
        Some(&snapshot),
        &RenderContext::default(),
        None,
    );
    assert_eq!(view.title, "Stats");
    assert_eq!(view.active_filter.as_deref(), Some("30d"));
    let filter_ids: Vec<&str> = view.filters.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(filter_ids, vec!["24h", "7d", "30d", "90d", "all"]);
    let tabs = view.tabs.as_deref().expect("stats view tabs");
    assert_eq!(tabs.len(), 7);
    let tab_ids: Vec<Option<&str>> = tabs.iter().map(|t| t.id.as_deref()).collect();
    assert_eq!(
        tab_ids,
        vec![
            Some("overview"),
            Some("models"),
            Some("providers"),
            Some("projects"),
            Some("subagents"),
            Some("tools"),
            Some("context"),
        ]
    );

    let overview = tab_plain(&view, 0);
    assert!(overview.contains("Sessions"));
    assert!(overview.contains("Highlights"));
    assert!(overview.contains("Active time"));
    assert!(overview.contains("22.2s"));
    assert!(overview.contains("Peak hour"));
    assert!(overview.contains("14:00-15:00 (Wed)"));
    assert!(overview.contains("Top Models"));

    let providers = tab_plain(&view, 2);
    assert!(providers.contains("Token Share by Provider"));
    assert!(providers.contains("Provider Breakdown"));
    assert!(providers.contains("test-provider"));
    assert!(providers.contains("100.0%"));
    assert!(providers.contains("$1.2500"));
    assert!(providers.contains("Total"));

    let projects = tab_plain(&view, 3);
    assert!(projects.contains("Token Share by Project"));
    assert!(projects.contains("Project Breakdown"));
    assert!(projects.contains("work/api"));
    assert!(projects.contains("50.0%"));
    assert!(projects.contains("11.1s"));
    assert!(projects.contains("personal/api"));
    assert!(projects.contains("33.3%"));
    assert!(projects.contains("(unattributed)"));
    assert!(projects.contains("240.0K"));

    let subagents = tab_plain(&view, 4);
    assert!(subagents.contains("Main vs Subagents"));
    assert!(subagents.contains("Main"));
    assert!(subagents.contains("66.7%"));
    assert!(subagents.contains("14.8s"));
    assert!(subagents.contains("Subagents"));
    assert!(subagents.contains("33.3%"));
    assert!(subagents.contains("7.4s"));
    assert!(subagents.contains("Subagent Profiles"));
    assert!(subagents.contains("reviewer"));
    assert!(subagents.contains("$0.4000"));

    let context = tab_plain(&view, 6);
    assert!(context.contains("Context Window"));
    assert!(context.contains("[Healthy]"));
    assert!(context.contains("Context Breakdown"));
    assert!(context.contains(&format!("{} Free space", UNICODE_GLYPHS.meter_empty)));

    let labeled_snapshot = SessionContextSnapshot {
        model_display_name: Some("Synthetic Display Model".to_owned()),
        provider: Some("raw-wire-provider".to_owned()),
        ..snapshot
    };
    let labeled_view = build_stats_view(
        StatsRange::Month,
        &report,
        Some(&labeled_snapshot),
        &RenderContext::default(),
        None,
    );
    let labeled_context = tab_plain(&labeled_view, 6);
    assert!(labeled_context.contains("Synthetic Display Model"));
    assert!(!labeled_context.contains("raw-wire-provider"));
}

#[test]
fn build_stats_view_appends_dynamic_calendar_filter_pill_within_caps() {
    let report = sample_report();
    let calendar_range = StatsRange::CalendarMonth {
        year: 2026,
        month: 3,
    };
    let view = build_stats_view(
        calendar_range,
        &report,
        None,
        &RenderContext::default(),
        None,
    );

    let tabs = view.tabs.as_deref().expect("stats view tabs");
    assert_eq!(tabs.len(), 7);
    assert!(tabs.len() <= 8);

    assert_eq!(view.filters.len(), 6);
    assert!(view.filters.len() <= 8);
    assert_eq!(view.active_filter.as_deref(), Some("2026-03"));
    let last = view.filters.last().expect("dynamic calendar pill");
    assert_eq!(last.id, "2026-03");
    assert_eq!(last.label, "March 2026");
    assert_eq!(last.args, "2026-03");
}

#[test]
fn subagents_tab_handles_main_only_turns_and_unnamed_profiles() {
    let mut main_only = sample_report();
    main_only.subagents = SubagentSummary {
        main: SubagentBucket {
            turns: 12,
            error_turns: 1,
            input_tokens: 120_000,
            output_tokens: 30_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 10_000,
            active_duration_ms: 22_200,
            cost_micros: Some(1_250_000),
            priced_turns: 12,
        },
        subagent: SubagentBucket::default(),
        by_profile: Vec::new(),
    };
    let main_view = build_stats_view(
        StatsRange::Month,
        &main_only,
        None,
        &RenderContext::default(),
        None,
    );
    let main_tab = tab_plain(&main_view, 4);
    assert!(main_tab.contains("Main vs Subagents"));
    assert!(main_tab.contains("No subagent turns recorded for Last 30 Days."));
    assert!(!main_tab.contains("Subagent Profiles"));

    let mut unnamed = sample_report();
    unnamed.subagents.by_profile[0].agent_profile = None;
    let unnamed_view = build_stats_view(
        StatsRange::Month,
        &unnamed,
        None,
        &RenderContext::default(),
        None,
    );
    let unnamed_tab = tab_plain(&unnamed_view, 4);
    assert!(unnamed_tab.contains("Subagent Profiles"));
    assert!(unnamed_tab.contains("(unnamed)"));
}

#[test]
fn build_stats_view_adapts_to_narrow_ascii_viewport() {
    let report = sample_report();
    let narrow = RenderContext {
        width: 60,
        glyphs: GlyphsInput {
            ascii: true,
            nerd: false,
            ..GlyphsInput::default()
        },
        theme: StatsTheme::default(),
    };
    let view = build_stats_view(StatsRange::Day, &report, None, &narrow, None);
    assert_eq!(view.active_filter.as_deref(), Some("24h"));
    let models = tab_plain(&view, 1);
    assert!(!models.contains("TPS"));
    assert!(!models.contains('█'));
}

#[test]
fn ascii_mode_emits_zero_unicode_middle_dots_across_all_tabs() {
    let report = sample_report();
    let mut snapshot = sample_session_context(50_000, 200_000);
    snapshot.compaction_threshold_tokens = Some(160_000);
    snapshot.instructions_tokens = 2_000;
    snapshot.skills_tokens = 1_000;
    snapshot.mcp_index_tokens = 1_000;
    snapshot.compaction_summary_tokens = 500;
    snapshot.largest_tool_output = Some(("read".to_owned(), 2_500));
    snapshot.session_input_tokens = 20_000;
    snapshot.session_cache_read_tokens = 60_000;
    snapshot.session_cache_write_tokens = 10_000;

    let ascii_ctx = RenderContext {
        width: 102,
        glyphs: GlyphsInput {
            ascii: true,
            nerd: false,
            ..GlyphsInput::default()
        },
        theme: StatsTheme::default(),
    };
    let view = build_stats_view(
        StatsRange::Month,
        &report,
        Some(&snapshot),
        &ascii_ctx,
        None,
    );
    let tabs = view.tabs.as_deref().expect("stats view tabs");
    for (idx, tab) in tabs.iter().enumerate() {
        let plain = tab_plain(&view, idx);
        assert!(
            !plain.contains('·'),
            "tab `{}` emitted Unicode middle dot in ASCII mode:\n{plain}",
            tab.label
        );
    }
    let context = tab_plain(&view, 6);
    assert!(context.contains(&format!("{} Free space", ASCII_GLYPHS.meter_empty)));
    assert!(context.contains(ASCII_GLYPHS.meter_empty));
}

#[test]
fn overview_swaps_fourth_kpi_to_output_tps_when_unpriced() {
    let mut report = sample_report();
    report.usage.cost_micros = None;
    let view = build_stats_view(
        StatsRange::Month,
        &report,
        None,
        &RenderContext::default(),
        None,
    );
    let overview = tab_plain(&view, 0);
    assert!(overview.contains("Output TPS"));
    assert!(overview.contains("45.2 tok/s"));
    assert!(!overview.contains("Est. Cost"));
}

#[test]
fn complete_zero_cost_shows_est_cost_in_overview_kpi() {
    let mut report = sample_report();
    report.usage.turns = 2;
    report.usage.priced_turns = 2;
    report.usage.cost_micros = Some(0);
    report.usage.by_model[0].turns = 2;
    report.usage.by_model[0].priced_turns = 2;
    report.usage.by_model[0].cost_micros = Some(0);

    let view = build_stats_view(
        StatsRange::Month,
        &report,
        None,
        &RenderContext::default(),
        None,
    );
    let overview = tab_plain(&view, 0);

    assert!(overview.contains("Est. Cost"), "{overview}");
    assert!(overview.contains("$0.0000"), "{overview}");
    assert!(!overview.contains("Output TPS"), "{overview}");
}

#[test]
fn partial_nonzero_cost_marks_approximate_value_and_coverage() {
    let mut report = sample_report();
    report.usage.turns = 4;
    report.usage.priced_turns = 2;
    report.usage.cost_micros = Some(125_000);
    report.usage.by_model[0].turns = 4;
    report.usage.by_model[0].priced_turns = 2;
    report.usage.by_model[0].cost_micros = Some(125_000);

    let view = build_stats_view(
        StatsRange::Month,
        &report,
        None,
        &RenderContext::default(),
        None,
    );
    let overview = tab_plain(&view, 0);
    let models = tab_plain(&view, 1);
    let table = models
        .split("Model Breakdown")
        .nth(1)
        .expect("Model Breakdown section");

    assert!(overview.contains("Est. Cost"), "{overview}");
    assert!(overview.contains("~$0.1250"), "{overview}");
    assert!(overview.contains("2/4 priced"), "{overview}");

    let model_row = table
        .lines()
        .find(|l| l.contains("test-model"))
        .expect("model row");
    let total_row = table
        .lines()
        .find(|l| l.starts_with("Total"))
        .expect("Total row");
    assert!(model_row.trim_end().ends_with("~$0.1250"), "`{model_row}`");
    assert!(total_row.trim_end().ends_with("~$0.1250"), "`{total_row}`");
}

#[test]
fn partial_zero_cost_falls_back_to_output_tps_and_hides_zero_cost() {
    let mut report = sample_report();
    report.usage.turns = 3;
    report.usage.priced_turns = 1;
    report.usage.cost_micros = Some(0);
    report.usage.by_model = vec![
        ModelUsageSummary {
            model: "mixed-model".to_owned(),
            turns: 2,
            error_turns: 0,
            share_pct: 66.7,
            input_tokens: 80_000,
            output_tokens: 20_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            output_tps: Some(40.0),
            avg_duration_ms: None,
            avg_ttft_ms: None,
            cost_micros: Some(0),
            priced_turns: 1,
        },
        ModelUsageSummary {
            model: "local-free".to_owned(),
            turns: 1,
            error_turns: 0,
            share_pct: 33.3,
            input_tokens: 40_000,
            output_tokens: 10_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            output_tps: Some(50.0),
            avg_duration_ms: None,
            avg_ttft_ms: None,
            cost_micros: Some(0),
            priced_turns: 1,
        },
    ];

    let view = build_stats_view(
        StatsRange::Month,
        &report,
        None,
        &RenderContext::default(),
        None,
    );
    let overview = tab_plain(&view, 0);
    let models = tab_plain(&view, 1);
    let table = models
        .split("Model Breakdown")
        .nth(1)
        .expect("Model Breakdown section");

    assert!(overview.contains("Output TPS"), "{overview}");
    assert!(!overview.contains("Est. Cost"), "{overview}");
    assert!(!overview.contains("$0.0000"), "{overview}");

    let mixed_row = table
        .lines()
        .find(|l| l.contains("mixed-model"))
        .expect("mixed-model row");
    let local_row = table
        .lines()
        .find(|l| l.contains("local-free"))
        .expect("local-free row");
    let total_row = table
        .lines()
        .find(|l| l.starts_with("Total"))
        .expect("Total row");
    assert!(mixed_row.trim_end().ends_with("--"), "`{mixed_row}`");
    assert!(local_row.trim_end().ends_with("$0.0000"), "`{local_row}`");
    assert!(total_row.trim_end().ends_with("--"), "`{total_row}`");
}

#[test]
fn wide_overview_aligns_kpi_and_highlights_dividers_and_fills_highlights_rule() {
    let report = sample_report();

    for width in [98u16, 99, 102, 120, 161] {
        let ctx = RenderContext {
            width,
            glyphs: GlyphsInput::default(),
            theme: StatsTheme::default(),
        };
        let view = build_stats_view(StatsRange::Month, &report, None, &ctx, None);
        let overview = tab_plain(&view, 0);
        let lines: Vec<&str> = overview.lines().collect();

        let kpi_line = lines[0];
        let kpi_dividers: Vec<usize> = kpi_line
            .match_indices('│')
            .map(|(byte_idx, _)| kpi_line[..byte_idx].width())
            .collect();
        assert_eq!(
            kpi_dividers.len(),
            3,
            "width {width} expected 3 KPI dividers in `{kpi_line}`"
        );
        let kpi_center_col = kpi_dividers[1];

        let highlights_heading_idx = lines
            .iter()
            .position(|l| l.contains("Highlights"))
            .unwrap_or_else(|| panic!("width {width} missing Highlights heading:\n{overview}"));
        let highlights_line = lines[highlights_heading_idx];
        let highlights_divider_byte = highlights_line
            .find('│')
            .unwrap_or_else(|| panic!("width {width} missing Highlights divider:\n{overview}"));
        let highlights_divider_col = highlights_line[..highlights_divider_byte].width();
        assert_eq!(
            highlights_divider_col, kpi_center_col,
            "width {width} divider mismatch: kpi={kpi_center_col}, highlights={highlights_divider_col}\n{overview}"
        );

        let rule_line = lines[highlights_heading_idx + 1];
        let rule_divider_byte = rule_line
            .find('│')
            .unwrap_or_else(|| panic!("width {width} missing rule divider:\n{overview}"));
        let right_rule = &rule_line[rule_divider_byte + '│'.len_utf8()..];
        let expected_right_w = usize::from(width) - (highlights_divider_col + 2);
        let rule_chars = right_rule.chars().filter(|&c| c == '─').count();
        assert_eq!(
            rule_chars, expected_right_w,
            "width {width} Highlights rule should fill right column ({expected_right_w}), got {rule_chars}:\n{rule_line}"
        );

        if width == 161 {
            let models = tab_plain(&view, 1);
            let models_rule = models
                .split("Model Breakdown")
                .nth(1)
                .and_then(|section| section.lines().find(|l| l.contains('─')))
                .expect("Model Breakdown horizontal rule");
            let models_rule_chars = models_rule.chars().filter(|&c| c == '─').count();
            assert!(
                models_rule_chars < usize::from(width),
                "fill_width=false table should stay compact at width {width}, got {models_rule_chars}"
            );
        }
    }
}

#[test]
fn top_models_uses_legible_bar_glyphs_and_pluralizes_turns() {
    let mut report = sample_report();
    report.usage.turns = 1;
    report.usage.error_turns = 1;
    report.usage.priced_turns = 1;
    report.usage.by_model = vec![
        ModelUsageSummary {
            model: "single-turn-model".to_owned(),
            turns: 1,
            error_turns: 1,
            share_pct: 60.0,
            input_tokens: 60_000,
            output_tokens: 15_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            output_tps: None,
            avg_duration_ms: None,
            avg_ttft_ms: None,
            cost_micros: Some(500_000),
            priced_turns: 1,
        },
        ModelUsageSummary {
            model: "multi-turn-model".to_owned(),
            turns: 2,
            error_turns: 0,
            share_pct: 40.0,
            input_tokens: 40_000,
            output_tokens: 10_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hit_pct: None,
            output_tps: None,
            avg_duration_ms: None,
            avg_ttft_ms: None,
            cost_micros: Some(300_000),
            priced_turns: 2,
        },
    ];

    let unicode_view = build_stats_view(
        StatsRange::Month,
        &report,
        None,
        &RenderContext::default(),
        None,
    );
    let unicode_overview = tab_plain(&unicode_view, 0);
    assert!(
        unicode_overview.contains("1 turn · 1 err"),
        "expected singular `1 turn · 1 err` in Sessions KPI:\n{unicode_overview}"
    );
    assert!(
        !unicode_overview.contains("1 turns"),
        "must not render `1 turns`:\n{unicode_overview}"
    );
    assert!(
        unicode_overview.contains("2 turns"),
        "expected plural `2 turns`:\n{unicode_overview}"
    );
    let top_models_section = unicode_overview
        .split("Top Models")
        .nth(1)
        .expect("Top Models section");
    assert!(
        top_models_section.contains("1 turn"),
        "expected singular `1 turn` in Top Models:\n{top_models_section}"
    );
    assert!(
        top_models_section.contains('▆'),
        "Unicode bar should use `▆`:\n{top_models_section}"
    );
    assert!(
        !top_models_section.contains('█'),
        "Unicode bar must not use full block `█`:\n{top_models_section}"
    );

    let ascii_ctx = RenderContext {
        width: 102,
        glyphs: GlyphsInput {
            ascii: true,
            nerd: false,
            ..GlyphsInput::default()
        },
        theme: StatsTheme::default(),
    };
    let ascii_view = build_stats_view(StatsRange::Month, &report, None, &ascii_ctx, None);
    let ascii_overview = tab_plain(&ascii_view, 0);
    let ascii_top_models = ascii_overview
        .split("Top Models")
        .nth(1)
        .expect("ASCII Top Models section");
    assert!(
        ascii_top_models.contains('#'),
        "ASCII bar should use `#`:\n{ascii_top_models}"
    );
    assert!(
        !ascii_top_models.contains('▆'),
        "ASCII bar must not contain `▆`:\n{ascii_top_models}"
    );
}

#[test]
fn overview_keeps_populated_heatmap_when_timeframe_is_empty() {
    let report = StatsReport {
        heatmap: vec![
            DailyActivity {
                date: "2026-06-09".to_owned(),
                value: 0,
                level: 0,
            },
            DailyActivity {
                date: "2026-06-10".to_owned(),
                value: 25_000,
                level: 4,
            },
        ],
        ..StatsReport::default()
    };
    let view = build_stats_view(
        StatsRange::Day,
        &report,
        None,
        &RenderContext::default(),
        None,
    );
    let overview = tab_plain(&view, 0);
    assert!(overview.contains("No usage events recorded"));
    assert!(overview.contains("Activity (last 24 weeks)"));
    assert!(overview.contains("1 active day"));
    assert!(!overview.contains("1 active days"));
}

#[test]
fn build_stats_view_handles_empty_report_and_missing_context() {
    let view = build_stats_view(
        StatsRange::Week,
        &StatsReport::default(),
        None,
        &RenderContext::default(),
        None,
    );
    assert_eq!(view.active_filter.as_deref(), Some("7d"));
    assert!(tab_plain(&view, 0).contains("No usage events recorded"));
    assert!(tab_plain(&view, 1).contains("No model usage recorded"));
    assert!(tab_plain(&view, 2).contains("No provider usage recorded"));
    assert!(tab_plain(&view, 3).contains("No project usage recorded"));
    assert!(tab_plain(&view, 4).contains("No agent usage recorded"));
    assert!(tab_plain(&view, 5).contains("No tool calls recorded"));
    assert!(tab_plain(&view, 6).contains("No active session context snapshot"));
}

#[test]
fn context_meter_status_transitions_across_thresholds() {
    for (name, used, expected_badge) in [
        ("59_pct", 59_000, "[Healthy]"),
        ("60_pct", 60_000, "[Caution]"),
        ("80_pct", 80_000, "[Caution]"),
        ("81_pct", 81_000, "[Near limit]"),
    ] {
        let view = build_stats_view(
            StatsRange::All,
            &StatsReport::default(),
            Some(&sample_session_context(used, 100_000)),
            &RenderContext::default(),
            None,
        );
        let context = tab_plain(&view, 6);
        assert!(
            context.contains(expected_badge),
            "case `{name}` expected `{expected_badge}` in:\n{context}"
        );
    }
}

#[test]
fn context_window_unknown_stays_healthy_without_false_near_limit_or_threshold() {
    let mut ctx = sample_session_context(42_000, 200_000);
    ctx.context_window = None;
    ctx.provider = None;

    let view = build_stats_view(
        StatsRange::Month,
        &StatsReport::default(),
        Some(&ctx),
        &RenderContext::default(),
        None,
    );
    let context = tab_plain(&view, 6);
    assert!(context.contains("[Healthy]"));
    assert!(context.contains("42.0K used (window unknown)"));
    assert!(context.contains("Window size unknown"));
    assert!(!context.contains("Free space"));
    assert!(!context.contains("auto-compact"));
    assert!(context.contains("Context usage is healthy"));
}

#[test]
fn context_tab_estimates_pre_turn_totals_and_shares_before_first_turn() {
    let mut pre_turn = SessionContextSnapshot {
        model: "test-model".to_owned(),
        provider: Some("test-provider".to_owned()),
        latest_context_tokens: 0,
        context_window: None,
        system_tokens: 0,
        instructions_tokens: 2_000,
        skills_tokens: 1_000,
        mcp_index_tokens: 1_000,
        tool_schema_tokens: 6_000,
        tool_count: 8,
        ..SessionContextSnapshot::default()
    };

    let unknown_window_view = build_stats_view(
        StatsRange::Month,
        &StatsReport::default(),
        Some(&pre_turn),
        &RenderContext::default(),
        None,
    );
    let unknown_window = tab_plain(&unknown_window_view, 6);
    assert!(unknown_window.contains("10.0K used (window unknown)"));
    assert!(unknown_window.contains("4.0K"));
    assert!(unknown_window.contains("40.0%"));
    assert!(unknown_window.contains("6.0K"));
    assert!(unknown_window.contains("60.0%"));
    assert!(unknown_window.contains("Total Used"));
    assert!(!unknown_window.contains("Free space"));

    pre_turn.context_window = Some(100_000);
    let known_window_view = build_stats_view(
        StatsRange::Month,
        &StatsReport::default(),
        Some(&pre_turn),
        &RenderContext::default(),
        None,
    );
    let known_window = tab_plain(&known_window_view, 6);
    assert!(known_window.contains("10.0% (10.0K / 100.0K)"));
    assert!(known_window.contains("4.0%"));
    assert!(known_window.contains("6.0%"));
    assert!(known_window.contains("Free space"));
    assert!(known_window.contains("90.0K"));
    assert!(known_window.contains("90.0%"));
}

#[test]
fn context_tab_renders_session_prompt_cache_hit_ratio_only_when_nonzero() {
    let no_cache = sample_session_context(40_000, 200_000);
    let view_without_cache = build_stats_view(
        StatsRange::Month,
        &StatsReport::default(),
        Some(&no_cache),
        &RenderContext::default(),
        None,
    );
    let plain_without_cache = tab_plain(&view_without_cache, 6);
    assert!(
        !plain_without_cache.contains("Session prompt cache"),
        "expected Session prompt cache line to be omitted when cache tokens are 0:\n{plain_without_cache}"
    );

    let mut with_cache = sample_session_context(40_000, 200_000);
    with_cache.session_input_tokens = 20_000;
    with_cache.session_cache_read_tokens = 70_000;
    with_cache.session_cache_write_tokens = 10_000;
    let view_with_cache = build_stats_view(
        StatsRange::Month,
        &StatsReport::default(),
        Some(&with_cache),
        &RenderContext::default(),
        None,
    );
    let plain_with_cache = tab_plain(&view_with_cache, 6);
    assert!(
        plain_with_cache.contains("Session prompt cache"),
        "expected Session prompt cache line:\n{plain_with_cache}"
    );
    assert!(
        plain_with_cache.contains("70.0% hit (70.0K read · 10.0K write)"),
        "expected 70.0% session cache hit ratio:\n{plain_with_cache}"
    );
}

#[test]
fn meter_threshold_pins_pointer_and_flips_label_at_right_edge() {
    let ctx = DrawCtx {
        theme: StatsTheme::default(),
        glyphs: &UNICODE_GLYPHS,
        breakpoint: Breakpoint::Wide,
    };
    for (name, pct, width, expected_col, expect_right_label) in [
        ("10_pct_wide", 10.0, 102u16, 10usize, true),
        ("80_pct_wide", 80.0, 102u16, 81usize, true),
        ("90_pct_wide", 90.0, 102u16, 91usize, false),
        ("100_pct_wide", 100.0, 102u16, 101usize, false),
        ("80_pct_narrow", 80.0, 30u16, 23usize, false),
        ("50_pct_tiny", 50.0, 10u16, 5usize, false),
    ] {
        let rendered = render_widget_to_ansi(width, 1, |f| {
            f.render_widget(
                Paragraph::new(meter_threshold_line(pct, None, width, ctx)),
                f.area(),
            );
        });
        let plain = strip_ansi(&rendered[0]);
        assert!(
            plain.width() <= usize::from(width),
            "case `{name}` overflowed width {width}: `{plain}`"
        );
        let pointer_byte = plain
            .find('▾')
            .unwrap_or_else(|| panic!("case `{name}` missing pointer in `{plain}`"));
        assert_eq!(plain[..pointer_byte].width(), expected_col, "case `{name}`");
        if expect_right_label {
            assert!(plain.contains(&format!("▾ auto-compact {pct:.0}%")));
        } else if width >= 20 {
            assert!(plain.contains(&format!("auto-compact {pct:.0}% ▾")));
        }
    }
}

#[test]
fn context_meter_uses_effective_threshold_pct_when_capped_below_configured_pct() {
    let report = sample_report();
    let mut snapshot = sample_session_context(150_000, 1_000_000);
    snapshot.auto_compact_threshold_pct = Some(80);
    snapshot.compaction_threshold_tokens = Some(400_000);

    let ctx = RenderContext::default();
    let view = build_stats_view(StatsRange::Month, &report, Some(&snapshot), &ctx, None);
    let context = tab_plain(&view, 6);
    assert!(
        context.contains("auto-compact 40% (400.0K)"),
        "expected effective 40% threshold label in Context tab:\n{context}"
    );
    assert!(
        !context.contains("auto-compact 80%"),
        "should not display uncapped 80% threshold label when capped at 400k:\n{context}"
    );

    let marker_line = context
        .lines()
        .find(|line| line.contains('▾'))
        .expect("Context tab should render threshold marker line");
    let pointer_byte = marker_line.find('▾').expect("marker line should contain ▾");
    assert_eq!(marker_line[..pointer_byte].width(), 40);
}

#[test]
fn context_tab_reconciles_positive_and_negative_deltas_and_attachments() {
    let base = SessionContextSnapshot {
        model: "test-model".to_owned(),
        provider: Some("test-provider".to_owned()),
        context_window: Some(100_000),
        ..SessionContextSnapshot::default()
    };

    let positive = SessionContextSnapshot {
        latest_context_tokens: 40_000,
        instructions_tokens: 4_000,
        skills_tokens: 1_000,
        tool_schema_tokens: 5_000,
        user_tokens: 6_000,
        assistant_tokens: 9_000,
        attachment_tokens: 3_000,
        ..base.clone()
    };
    let positive_plain = render_context_tab(&positive);
    assert!(positive_plain.contains("% of window"), "{positive_plain}");
    assert!(
        positive_plain
            .lines()
            .any(|l| l.contains("Conversation messages") && l.contains("15.0K")),
        "attachments must not be folded into Conversation messages:\n{positive_plain}"
    );
    assert!(
        positive_plain
            .lines()
            .any(|l| l.contains("Attachments") && l.contains("3.0K") && l.contains("3.0%")),
        "expected Attachments row:\n{positive_plain}"
    );
    assert!(
        positive_plain.lines().any(|l| {
            l.contains("Estimate reconciliation") && l.contains("+12.0K") && l.contains("+12.0%")
        }),
        "expected positive Estimate reconciliation row:\n{positive_plain}"
    );
    assert!(
        positive_plain
            .lines()
            .any(|l| l.contains("Total Used") && l.contains("40.0K") && l.contains("40.0%")),
        "expected reconciled Total Used row:\n{positive_plain}"
    );
    assert!(
        positive_plain
            .lines()
            .any(|l| l.contains("Free space") && l.contains("60.0K") && l.contains("60.0%")),
        "expected reconciled Free space row:\n{positive_plain}"
    );
    let recon_idx = positive_plain
        .lines()
        .position(|l| l.contains("Estimate reconciliation"))
        .expect("Estimate reconciliation row");
    let total_idx = positive_plain
        .lines()
        .position(|l| l.contains("Total Used"))
        .expect("Total Used row");
    let free_idx = positive_plain
        .lines()
        .position(|l| l.contains("Free space"))
        .expect("Free space row");
    assert!(
        recon_idx < total_idx && total_idx < free_idx,
        "expected Estimate reconciliation < Total Used < Free space:\n{positive_plain}"
    );

    let negative = SessionContextSnapshot {
        latest_context_tokens: 30_000,
        instructions_tokens: 5_000,
        tool_schema_tokens: 10_000,
        user_tokens: 12_000,
        assistant_tokens: 13_000,
        ..base
    };
    let negative_plain = render_context_tab(&negative);
    assert!(
        !negative_plain.contains("Attachments"),
        "Attachments row should be omitted when 0:\n{negative_plain}"
    );
    assert!(
        negative_plain.lines().any(|l| {
            l.contains("Estimate reconciliation") && l.contains("-10.0K") && l.contains("-10.0%")
        }),
        "expected negative Estimate reconciliation row:\n{negative_plain}"
    );
    assert!(
        negative_plain
            .lines()
            .any(|l| l.contains("Total Used") && l.contains("30.0K") && l.contains("30.0%")),
        "expected reconciled Total Used row:\n{negative_plain}"
    );
    assert!(
        negative_plain
            .lines()
            .any(|l| l.contains("Free space") && l.contains("70.0K") && l.contains("70.0%")),
        "expected reconciled Free space row:\n{negative_plain}"
    );
}

#[test]
fn context_tab_tiny_delta_omits_sign_when_share_rounds_to_zero() {
    let base = SessionContextSnapshot {
        model: "test-model".to_owned(),
        provider: Some("test-provider".to_owned()),
        context_window: Some(100_000),
        instructions_tokens: 10_000,
        ..SessionContextSnapshot::default()
    };

    for (label, latest, expected_tokens, forbidden_share) in [
        ("tiny positive", 10_001, "+1", "+0.0%"),
        ("tiny negative", 9_999, "-1", "-0.0%"),
    ] {
        let snapshot = SessionContextSnapshot {
            latest_context_tokens: latest,
            ..base.clone()
        };
        let plain = render_context_tab(&snapshot);
        let row = plain
            .lines()
            .find(|l| l.contains("Estimate reconciliation"))
            .unwrap_or_else(|| panic!("case `{label}` missing Estimate reconciliation:\n{plain}"));
        assert!(
            row.contains(expected_tokens) && row.contains("0.0%") && !row.contains(forbidden_share),
            "case `{label}` expected `{expected_tokens}` and unsigned `0.0%` in `{row}`"
        );
    }
}

#[test]
fn context_tab_omits_reconciliation_on_exact_or_local_and_surfaces_overage() {
    let base = SessionContextSnapshot {
        model: "test-model".to_owned(),
        provider: Some("test-provider".to_owned()),
        context_window: Some(100_000),
        ..SessionContextSnapshot::default()
    };

    for (label, snapshot) in [
        (
            "exact match",
            SessionContextSnapshot {
                latest_context_tokens: 25_000,
                instructions_tokens: 5_000,
                tool_schema_tokens: 5_000,
                user_tokens: 6_000,
                assistant_tokens: 9_000,
                ..base.clone()
            },
        ),
        (
            "local-only fallback",
            SessionContextSnapshot {
                latest_context_tokens: 0,
                instructions_tokens: 5_000,
                user_tokens: 15_000,
                ..base.clone()
            },
        ),
    ] {
        let plain = render_context_tab(&snapshot);
        assert!(
            !plain.contains("Estimate reconciliation"),
            "case `{label}` should omit Estimate reconciliation:\n{plain}"
        );
    }

    let over_window = SessionContextSnapshot {
        latest_context_tokens: 125_000,
        instructions_tokens: 25_000,
        user_tokens: 100_000,
        ..base
    };
    let over_plain = render_context_tab(&over_window);
    assert!(
        over_plain
            .lines()
            .any(|l| l.contains("Total Used") && l.contains("125.0K") && l.contains("125.0%")),
        "expected over-window Total Used row:\n{over_plain}"
    );
    assert!(
        over_plain.lines().any(|l| {
            l.contains("Free space")
                && l.contains(" 0 ")
                && l.contains("0.0%")
                && l.contains("25.0K over window")
        }),
        "expected over-window note on Free space row:\n{over_plain}"
    );
}

#[test]
fn context_tab_unknown_window_uses_used_share_header_and_total_share_cell() {
    let used_unknown = SessionContextSnapshot {
        model: "test-model".to_owned(),
        context_window: None,
        latest_context_tokens: 10_000,
        instructions_tokens: 2_000,
        user_tokens: 8_000,
        ..SessionContextSnapshot::default()
    };
    let used_plain = render_context_tab(&used_unknown);
    assert!(used_plain.contains("% of used"), "{used_plain}");
    assert!(
        used_plain
            .lines()
            .any(|l| l.contains("Total Used") && l.contains("10.0K") && l.contains("100.0%")),
        "expected Total Used share cell to show 100.0% when window is unknown:\n{used_plain}"
    );

    let zero_unknown = SessionContextSnapshot {
        model: "test-model".to_owned(),
        context_window: None,
        ..SessionContextSnapshot::default()
    };
    let zero_plain = render_context_tab(&zero_unknown);
    assert!(zero_plain.contains("% of used"), "{zero_plain}");
    assert!(
        zero_plain
            .lines()
            .any(|l| l.contains("Total Used") && l.contains("--")),
        "expected Total Used share cell to show `--` when used == 0 and window unknown:\n{zero_plain}"
    );
}

#[test]
fn build_stats_view_never_overflows_viewport_width_including_narrow_widths() {
    let report = sample_report();
    let snapshot = sample_session_context(42_000, 200_000);
    for width in [1u16, 12, 15, 30, 60, 102] {
        let ctx = RenderContext {
            width,
            glyphs: GlyphsInput::default(),
            theme: StatsTheme::default(),
        };
        let view = build_stats_view(StatsRange::Month, &report, Some(&snapshot), &ctx, None);
        let tabs = view.tabs.as_deref().expect("stats view tabs");
        assert_eq!(tabs.len(), 7);
        for tab in tabs {
            for (row_idx, line) in tab.lines.iter().enumerate() {
                let plain = strip_ansi(line);
                assert!(
                    plain.width() <= usize::from(width),
                    "tab `{}` row {row_idx} at width {width} overflowed ({}): `{plain}`",
                    tab.label,
                    plain.width()
                );
            }
        }
    }
}

#[test]
fn tools_footer_weights_averages_by_non_null_sample_counts() {
    let mut report = sample_report();
    report.tools = vec![
        ToolUsageSummary {
            tool_name: "read".to_owned(),
            calls: 100,
            share_pct: 90.9,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: Some(100.0),
            max_duration_ms: Some(100),
            duration_samples: 1,
            avg_output_bytes: Some(100.0),
            output_bytes_samples: 1,
        },
        ToolUsageSummary {
            tool_name: "bash".to_owned(),
            calls: 10,
            share_pct: 9.1,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: Some(300.0),
            max_duration_ms: Some(450),
            duration_samples: 3,
            avg_output_bytes: Some(500.0),
            output_bytes_samples: 3,
        },
    ];

    let ctx = RenderContext {
        width: 100,
        glyphs: GlyphsInput::default(),
        theme: StatsTheme::default(),
    };
    let view = build_stats_view(StatsRange::Month, &report, None, &ctx, None);
    let tools_tab = view
        .tabs
        .as_deref()
        .expect("stats view tabs")
        .iter()
        .find(|t| t.id.as_deref() == Some("tools"))
        .expect("tools tab");
    let footer = tools_tab
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .find(|l| l.starts_with("Total"))
        .expect("tools footer line");

    assert!(footer.contains("250ms"), "expected 250ms in `{footer}`");
    assert!(footer.contains("400 B"), "expected 400 B in `{footer}`");
}

#[test]
fn build_stats_view_emits_aligned_heatmap_inspect_regions_across_layouts() {
    let mut populated = sample_report();
    let target_date = populated.heatmap.last().expect("heatmap day").date.clone();
    populated.daily_trends = vec![DailyTrendPoint {
        date: target_date.clone(),
        turns: 6,
        error_turns: 0,
        sessions: 2,
        input_tokens: 10_000,
        output_tokens: 5_000,
        cache_read_tokens: 2_000,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        cost_micros: Some(420_000),
        cache_hit_pct: Some(16.7),
        avg_duration_ms: Some(1_200.0),
    }];

    let mut empty_range = populated.clone();
    empty_range.usage = UsageSummary::default();

    for (label, report, width) in [
        ("wide", &populated, 110u16),
        ("narrow_stacked", &populated, 50),
        ("empty_range_with_history", &empty_range, 80),
    ] {
        let ctx = RenderContext {
            width,
            glyphs: GlyphsInput {
                ascii: true,
                ..GlyphsInput::default()
            },
            ..RenderContext::default()
        };
        let view = build_stats_view(StatsRange::Month, report, None, &ctx, None);
        let overview = &view.tabs.as_deref().expect("stats tabs")[0];
        assert!(
            !overview.regions.is_empty(),
            "{label}: overview should emit heatmap day inspect regions"
        );
        let mut saw_trend_day = false;
        for region in &overview.regions {
            assert_eq!(region.width, 1, "{label}");
            assert_eq!(region.height, 1, "{label}");
            let plain = strip_ansi(&overview.lines[usize::from(region.row)]);
            let glyph = slice_cols(&plain, region.col, region.width);
            assert!(
                ASCII_GLYPHS.heatmap_levels.contains(&glyph.as_str()),
                "{label}: region at ({}, {}) hit `{glyph}` instead of heatmap glyph in `{plain}`",
                region.row,
                region.col
            );
            match &region.action {
                HitRegionAction::Inspect {
                    title: Some(date),
                    content,
                } if *date == target_date => {
                    saw_trend_day = true;
                    assert!(content.contains("17.0K tokens"), "{label}: {content}");
                    assert!(content.contains("$0.4200"), "{label}: {content}");
                    assert!(content.contains("2 sessions"), "{label}: {content}");
                    assert!(content.contains("6 turns"), "{label}: {content}");
                }
                HitRegionAction::Inspect {
                    title: Some(_),
                    content,
                } => {
                    assert_ne!(content, "", "{label}");
                }
                other => panic!("{label}: unexpected overview region action: {other:?}"),
            }
        }
        assert!(
            saw_trend_day,
            "{label}: expected Inspect region for {target_date}"
        );
    }
}

#[test]
fn build_stats_view_emits_aligned_table_sort_regions_across_tabs_and_breakpoints() {
    let report = sample_report();
    let usage_headers = |first: &'static str| {
        [
            (first, "30d --sort name"),
            ("Turns", "30d --sort turns"),
            ("In", "30d --sort in"),
            ("Out", "30d --sort out"),
            ("Cache %", "30d --sort cache"),
            ("TPS", "30d --sort tps"),
            ("Est. Cost", "30d --sort cost"),
        ]
    };
    let project_headers = [
        ("Project", "30d --sort name"),
        ("Sessions", "30d --sort sessions"),
        ("Turns", "30d --sort turns"),
        ("Tokens", "30d --sort tokens"),
        ("Active", "30d --sort active"),
        ("Est. Cost", "30d --sort cost"),
    ];
    let tool_headers = [
        ("Tool", "30d --sort name"),
        ("Calls", "30d --sort calls"),
        ("Share", "30d --sort calls"),
        ("Err %", "30d --sort errors"),
        ("Avg Time", "30d --sort duration"),
        ("Avg Out", "30d --sort output"),
    ];
    let model_wide = usage_headers("Model");
    let provider_wide = usage_headers("Provider");
    let model_medium = [
        model_wide[0],
        model_wide[1],
        model_wide[2],
        model_wide[3],
        model_wide[4],
        model_wide[6],
    ];

    for (width, tab_idx, expected) in [
        (110u16, 1usize, model_wide.as_slice()),
        (110, 2, provider_wide.as_slice()),
        (110, 3, project_headers.as_slice()),
        (110, 5, tool_headers.as_slice()),
        (85, 1, model_medium.as_slice()),
        (60, 1, &model_wide[..4]),
        (60, 5, &tool_headers[..4]),
    ] {
        let ctx = RenderContext {
            width,
            glyphs: GlyphsInput {
                ascii: true,
                ..GlyphsInput::default()
            },
            ..RenderContext::default()
        };
        let view = build_stats_view(StatsRange::Month, &report, None, &ctx, None);
        let tab = &view.tabs.as_deref().expect("stats tabs")[tab_idx];
        assert_eq!(tab.regions.len(), expected.len(), "w={width} tab={tab_idx}");
        for (region, (label, args)) in tab.regions.iter().zip(expected) {
            let plain = strip_ansi(&tab.lines[usize::from(region.row)]);
            let cell = slice_cols(&plain, region.col, region.width);
            assert_eq!(
                cell.trim(),
                *label,
                "w={width} tab={tab_idx} region ({}, {}, {}) in `{plain}`",
                region.row,
                region.col,
                region.width
            );
            assert_eq!(
                region.action,
                HitRegionAction::Reinvoke {
                    args: (*args).to_owned(),
                }
            );
        }
    }
}

#[test]
fn build_stats_view_sorts_breakdowns_and_preserves_sort_in_filter_args() {
    let mut report = sample_report();
    let mut unpriced_model = report.usage.by_model[0].clone();
    unpriced_model.model = "alpha-unpriced".to_owned();
    unpriced_model.input_tokens = 500_000;
    unpriced_model.output_tokens = 500;
    unpriced_model.cache_read_tokens = 0;
    unpriced_model.cache_write_tokens = 0;
    unpriced_model.cache_hit_pct = None;
    unpriced_model.output_tps = None;
    unpriced_model.cost_micros = None;
    unpriced_model.priced_turns = 0;
    report.usage.by_model.insert(0, unpriced_model);

    let mut second_provider = report.by_provider[0].clone();
    second_provider.provider = "alpha-provider".to_owned();
    second_provider.input_tokens = 500;
    report.by_provider.push(second_provider);

    report.by_project[2].sessions = 10;

    let mut slow_tool = report.tools[0].clone();
    slow_tool.tool_name = "slow-tool".to_owned();
    slow_tool.calls = 1;
    slow_tool.avg_duration_ms = Some(9_000.0);
    let mut unmeasured_tool = report.tools[0].clone();
    unmeasured_tool.tool_name = "unmeasured-tool".to_owned();
    unmeasured_tool.calls = 2;
    unmeasured_tool.avg_duration_ms = None;
    report.tools.push(slow_tool);
    report.tools.push(unmeasured_tool);

    let ctx = RenderContext {
        width: 110,
        ..RenderContext::default()
    };

    let by_cost = build_stats_view(
        StatsRange::Month,
        &report,
        None,
        &ctx,
        Some(StatsSort::Cost),
    );
    let filter_args: Vec<&str> = by_cost.filters.iter().map(|f| f.args.as_str()).collect();
    assert_eq!(
        filter_args,
        vec![
            "24h --sort cost",
            "7d --sort cost",
            "30d --sort cost",
            "90d --sort cost",
            "all --sort cost",
        ]
    );
    for (label, sort, tab_idx, first, second) in [
        ("cost", StatsSort::Cost, 1, "test-model", "alpha-unpriced"),
        ("cache", StatsSort::Cache, 1, "test-model", "alpha-unpriced"),
        ("tps", StatsSort::Tps, 1, "test-model", "alpha-unpriced"),
        (
            "prov",
            StatsSort::Name,
            2,
            "alpha-provider",
            "test-provider",
        ),
        ("proj", StatsSort::Sessions, 3, "(unattributed)", "work/api"),
        (
            "dur",
            StatsSort::Duration,
            5,
            "slow-tool",
            "unmeasured-tool",
        ),
    ] {
        let view = build_stats_view(StatsRange::Month, &report, None, &ctx, Some(sort));
        let plain = tab_plain(&view, tab_idx);
        assert!(
            plain.find(first).unwrap() < plain.find(second).unwrap(),
            "{label}: expected `{first}` before `{second}`:\n{plain}"
        );
    }
}

fn sample_report() -> StatsReport {
    StatsReport {
        usage: UsageSummary {
            sessions: 4,
            turns: 12,
            error_turns: 1,
            input_tokens: 120_000,
            output_tokens: 30_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 10_000,
            cache_hit_pct: Some(38.1),
            avg_duration_ms: Some(1_850.0),
            avg_ttft_ms: Some(320.0),
            output_tps: Some(45.2),
            cost_micros: Some(1_250_000),
            priced_turns: 12,
            active_duration_ms: 22_200,
            by_model: vec![ModelUsageSummary {
                model: "test-model".to_owned(),
                turns: 12,
                error_turns: 1,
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
                priced_turns: 12,
            }],
        },
        by_provider: vec![ProviderUsageSummary {
            provider: "test-provider".to_owned(),
            turns: 12,
            error_turns: 1,
            share_pct: 100.0,
            input_tokens: 120_000,
            output_tokens: 30_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 10_000,
            cache_hit_pct: Some(38.1),
            output_tps: Some(45.2),
            avg_duration_ms: Some(1_850.0),
            cost_micros: Some(1_250_000),
            priced_turns: 12,
        }],
        by_project: sample_projects(),
        subagents: sample_subagents(),
        activity_rhythm: ActivityRhythm {
            by_hour: vec![HourlyActivity {
                hour: 14,
                turns: 12,
                tokens: 240_000,
            }],
            by_weekday: vec![WeekdayActivity {
                weekday: 2,
                turns: 12,
                tokens: 240_000,
            }],
            peak_hour: Some(14),
            peak_weekday: Some(2),
        },
        tools: vec![ToolUsageSummary {
            tool_name: "read".to_owned(),
            calls: 9,
            share_pct: 100.0,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: Some(14.0),
            max_duration_ms: Some(28),
            duration_samples: 9,
            avg_output_bytes: Some(2_048.0),
            output_bytes_samples: 9,
        }],
        heatmap: vec![DailyActivity {
            date: "2026-12-01".to_owned(),
            value: 15_000,
            level: 3,
        }],
        daily_trends: Vec::new(),
        current_streak_days: 3,
        longest_streak_days: 5,
        peak_day: Some(("2026-12-01".to_owned(), 15_000)),
        favorite_model: Some(("test-model".to_owned(), 100.0)),
    }
}

fn sample_projects() -> Vec<ProjectUsageSummary> {
    vec![
        ProjectUsageSummary {
            project_root: Some("/workspace/work/api".to_owned()),
            sessions: 2,
            turns: 6,
            error_turns: 0,
            share_pct: 50.0,
            input_tokens: 60_000,
            output_tokens: 15_000,
            cache_read_tokens: 40_000,
            cache_write_tokens: 5_000,
            cache_hit_pct: Some(38.1),
            active_duration_ms: 11_100,
            cost_micros: Some(625_000),
            priced_turns: 6,
        },
        ProjectUsageSummary {
            project_root: Some("/workspace/personal/api".to_owned()),
            sessions: 1,
            turns: 4,
            error_turns: 1,
            share_pct: 33.3,
            input_tokens: 40_000,
            output_tokens: 10_000,
            cache_read_tokens: 26_000,
            cache_write_tokens: 4_000,
            cache_hit_pct: Some(37.1),
            active_duration_ms: 7_400,
            cost_micros: Some(425_000),
            priced_turns: 4,
        },
        ProjectUsageSummary {
            project_root: None,
            sessions: 1,
            turns: 2,
            error_turns: 0,
            share_pct: 16.7,
            input_tokens: 20_000,
            output_tokens: 5_000,
            cache_read_tokens: 14_000,
            cache_write_tokens: 1_000,
            cache_hit_pct: Some(40.0),
            active_duration_ms: 3_700,
            cost_micros: Some(200_000),
            priced_turns: 2,
        },
    ]
}

fn sample_subagents() -> SubagentSummary {
    SubagentSummary {
        main: SubagentBucket {
            turns: 8,
            error_turns: 1,
            input_tokens: 80_000,
            output_tokens: 20_000,
            cache_read_tokens: 50_000,
            cache_write_tokens: 10_000,
            active_duration_ms: 14_800,
            cost_micros: Some(850_000),
            priced_turns: 8,
        },
        subagent: SubagentBucket {
            turns: 4,
            error_turns: 0,
            input_tokens: 40_000,
            output_tokens: 10_000,
            cache_read_tokens: 30_000,
            cache_write_tokens: 0,
            active_duration_ms: 7_400,
            cost_micros: Some(400_000),
            priced_turns: 4,
        },
        by_profile: vec![AgentProfileUsageSummary {
            agent_profile: Some("reviewer".to_owned()),
            turns: 4,
            error_turns: 0,
            share_pct: 100.0,
            input_tokens: 40_000,
            output_tokens: 10_000,
            cache_read_tokens: 30_000,
            cache_write_tokens: 0,
            cache_hit_pct: Some(42.9),
            active_duration_ms: 7_400,
            cost_micros: Some(400_000),
            priced_turns: 4,
        }],
    }
}

fn sample_session_context(used: u64, window: u64) -> SessionContextSnapshot {
    SessionContextSnapshot {
        model: "test-model".to_owned(),
        provider: Some("test-provider".to_owned()),
        context_window: Some(window),
        latest_context_tokens: used,
        auto_compact_threshold_pct: Some(80),
        system_tokens: 4_000,
        tool_schema_tokens: 6_000,
        user_tokens: 10_000,
        assistant_tokens: 15_000,
        tool_output_tokens: 12_000,
        reasoning_tokens: 3_000,
        user_turns: 4,
        assistant_messages: 5,
        tool_count: 10,
        tool_result_count: 7,
        ..SessionContextSnapshot::default()
    }
}

fn tab_plain(view: &StatsView, tab_idx: usize) -> String {
    view.tabs.as_deref().expect("stats view tabs")[tab_idx]
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            _ = chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn render_context_tab(snapshot: &SessionContextSnapshot) -> String {
    tab_plain(
        &build_stats_view(
            StatsRange::Month,
            &StatsReport::default(),
            Some(snapshot),
            &RenderContext::default(),
            None,
        ),
        6,
    )
}

fn slice_cols(line: &str, col: u16, width: u16) -> String {
    let start = usize::from(col);
    let end = start.saturating_add(usize::from(width));
    let mut cur = 0usize;
    let mut out = String::new();
    for ch in line.chars() {
        let ch_w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur >= start && cur < end {
            out.push(ch);
        }
        cur = cur.saturating_add(ch_w);
        if cur >= end {
            break;
        }
    }
    out
}
