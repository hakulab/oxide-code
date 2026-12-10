//! Autonomous 4-tab ANSI fullscreen view renderer for `/stats`.

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

use crate::ansi::{
    RenderContext, RenderGlyphs, RenderTheme, Style, StyledSpan, pad_left, pad_right,
    render_ansi_line, truncate_to_width, wrap_words,
};
use crate::db::{
    DailyActivity, StatsRange, StatsReport, ToolUsageSummary, UsageSummary, u64_to_f64,
};
use crate::report::{format_bytes, format_cost_usd, format_duration_ms, format_pct, format_tokens};

const TOP_MODELS_LIMIT: usize = 5;
const WIDE_MIN_WIDTH: u16 = 98;
const MEDIUM_MIN_WIDTH: u16 = 78;
const PAIR_GAP_WIDTH: usize = 3;
const TABLE_COL_GAP: usize = 2;
const TABLE_MIN_COL_WIDTH: usize = 4;
const HEATMAP_GUTTER_WIDTH: usize = 4;

/// Wire-compatible snapshot of the active session's context window passed via `command/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionContextSnapshot {
    /// Active wire model identifier.
    pub model: String,
    /// Active provider name, if any.
    pub provider: Option<String>,
    /// Active session identifier, if any.
    pub session_id: Option<String>,
    /// Configured model context window size in tokens, if known.
    pub context_window: Option<u64>,
    /// Latest provider-reported context fill in tokens.
    #[serde(default)]
    pub latest_context_tokens: u64,
    /// Configured auto-compaction threshold percentage (`0..=100`), when enabled.
    pub auto_compact_threshold_pct: Option<u8>,
    /// Estimated tokens occupied by the active system prompt.
    #[serde(default)]
    pub system_tokens: u64,
    /// Estimated tokens occupied by active tool JSON schemas.
    #[serde(default)]
    pub tool_schema_tokens: u64,
    /// Estimated tokens occupied by a leading compaction summary message.
    #[serde(default)]
    pub compaction_summary_tokens: u64,
    /// Estimated tokens occupied by user text turns.
    #[serde(default)]
    pub user_tokens: u64,
    /// Estimated tokens occupied by assistant text and tool call arguments.
    #[serde(default)]
    pub assistant_tokens: u64,
    /// Estimated tokens occupied by tool result outputs.
    #[serde(default)]
    pub tool_output_tokens: u64,
    /// Estimated tokens occupied by reasoning and redacted reasoning blocks.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Estimated tokens occupied by multimodal attachments.
    #[serde(default)]
    pub attachment_tokens: u64,
    /// Number of human user turns in the active conversation history.
    #[serde(default)]
    pub user_turns: u64,
    /// Number of assistant messages in the active conversation history.
    #[serde(default)]
    pub assistant_messages: u64,
    /// Number of registered tools exposed to the model.
    #[serde(default)]
    pub tool_count: u64,
    /// Number of deferred tool schemas currently loaded in the session.
    #[serde(default)]
    pub deferred_tools_loaded: u64,
    /// Number of tool result blocks in the active conversation history.
    #[serde(default)]
    pub tool_result_count: u64,
    /// Tool name and estimated token size of the largest tool result in the session, if any.
    pub largest_tool_output: Option<(String, u64)>,
}

/// Minimal shell view payload serialized into `command/invoke` responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatsView {
    /// Human-readable view title.
    pub title: String,
    /// Interactive timeframe filter presets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<ViewFilter>,
    /// Identifier of the currently active filter, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_filter: Option<String>,
    /// Ordered ANSI-rendered tabs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<ViewTab>,
}

/// Filter preset in [`StatsView::filters`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewFilter {
    /// Stable filter identifier.
    pub id: String,
    /// Short display label.
    pub label: String,
    /// Command arguments passed when selected.
    pub args: String,
}

/// Single pre-rendered tab in [`StatsView::tabs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewTab {
    /// Stable tab identifier.
    pub id: String,
    /// Short display label.
    pub label: String,
    /// Optional secondary scope label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    /// Whether top-level filters apply to this tab.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub filterable: bool,
    /// ANSI SGR-encoded lines rendered for the host viewport.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Breakpoint {
    Wide,
    Medium,
    Narrow,
}

impl Breakpoint {
    const fn from_width(width: u16) -> Self {
        if width >= WIDE_MIN_WIDTH {
            Self::Wide
        } else if width >= MEDIUM_MIN_WIDTH {
            Self::Medium
        } else {
            Self::Narrow
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ViewGlyphs {
    ascii: bool,
    sep: &'static str,
    heatmap_levels: [&'static str; 5],
    bar_filled: &'static str,
    bar_empty: &'static str,
    meter_segments: [&'static str; 5],
    meter_empty: &'static str,
    threshold_marker: &'static str,
    rule_h: char,
    rule_v: &'static str,
    notice_bar: &'static str,
    notice_info: &'static str,
    notice_tip: &'static str,
    notice_warning: &'static str,
}

const ASCII_GLYPHS: ViewGlyphs = ViewGlyphs {
    ascii: true,
    sep: " | ",
    heatmap_levels: [".", ":", "+", "#", "@"],
    bar_filled: "#",
    bar_empty: ".",
    meter_segments: ["#", "=", "+", "-", "."],
    meter_empty: "_",
    threshold_marker: "v",
    rule_h: '-',
    rule_v: "|",
    notice_bar: "| ",
    notice_info: "[i]",
    notice_tip: "[*]",
    notice_warning: "[!]",
};

const NERD_GLYPHS: ViewGlyphs = ViewGlyphs {
    ascii: false,
    sep: " · ",
    heatmap_levels: ["·", "░", "▒", "▓", "█"],
    bar_filled: "█",
    bar_empty: "░",
    meter_segments: ["█", "▓", "▒", "░", "·"],
    meter_empty: "─",
    threshold_marker: "▾",
    rule_h: '─',
    rule_v: "│",
    notice_bar: "▎ ",
    notice_info: "\u{f05a}",
    notice_tip: "\u{f0eb}",
    notice_warning: "\u{f071}",
};

const UNICODE_GLYPHS: ViewGlyphs = ViewGlyphs {
    ascii: false,
    sep: " · ",
    heatmap_levels: ["·", "░", "▒", "▓", "█"],
    bar_filled: "█",
    bar_empty: "░",
    meter_segments: ["█", "▓", "▒", "░", "·"],
    meter_empty: "─",
    threshold_marker: "▾",
    rule_h: '─',
    rule_v: "│",
    notice_bar: "▎ ",
    notice_info: "ℹ",
    notice_tip: "✦",
    notice_warning: "▲",
};

impl ViewGlyphs {
    const fn from_render(glyphs: RenderGlyphs) -> &'static Self {
        if glyphs.ascii {
            &ASCII_GLYPHS
        } else if glyphs.nerd {
            &NERD_GLYPHS
        } else {
            &UNICODE_GLYPHS
        }
    }
}

#[derive(Clone, Copy)]
struct DrawCtx {
    theme: RenderTheme,
    glyphs: &'static ViewGlyphs,
    breakpoint: Breakpoint,
}

type StyledLine = Vec<StyledSpan>;

/// Builds the 4-tab ANSI [`StatsView`] (`Overview`, `Models`, `Tools`, `Context`) for `render_ctx`.
pub fn build_stats_view(
    range: StatsRange,
    report: &StatsReport,
    session_context: Option<&SessionContextSnapshot>,
    render_ctx: &RenderContext,
) -> StatsView {
    let ctx = DrawCtx {
        theme: render_ctx.theme,
        glyphs: ViewGlyphs::from_render(render_ctx.glyphs),
        breakpoint: Breakpoint::from_width(render_ctx.width),
    };
    let width = usize::from(render_ctx.width);

    StatsView {
        title: "Stats".to_owned(),
        filters: vec![
            ViewFilter {
                id: "24h".to_owned(),
                label: "24h".to_owned(),
                args: "24h".to_owned(),
            },
            ViewFilter {
                id: "7d".to_owned(),
                label: "7d".to_owned(),
                args: "7d".to_owned(),
            },
            ViewFilter {
                id: "30d".to_owned(),
                label: "30d".to_owned(),
                args: "30d".to_owned(),
            },
            ViewFilter {
                id: "all".to_owned(),
                label: "All".to_owned(),
                args: "all".to_owned(),
            },
        ],
        active_filter: Some(range.filter_id().to_owned()),
        tabs: vec![
            build_overview_tab(range, report, width, ctx),
            build_models_tab(range, &report.usage, width, ctx),
            build_tools_tab(range, &report.tools, width, ctx),
            build_context_tab(session_context, width, ctx),
        ],
    }
}

fn finalize_lines(lines: Vec<StyledLine>) -> Vec<String> {
    lines.into_iter().map(|l| render_ansi_line(&l)).collect()
}

fn build_overview_tab(
    range: StatsRange,
    report: &StatsReport,
    width: usize,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines: Vec<StyledLine> = Vec::new();
    let usage = &report.usage;

    if usage.turns == 0 {
        lines.extend(render_notice(
            NoticeTone::Info,
            &format!(
                "No usage events recorded for {}. Start a conversation or switch the timeframe filter above.",
                range.label()
            ),
            width,
            ctx,
        ));
        if report.heatmap.iter().any(|day| day.value > 0) {
            lines.push(Vec::new());
            lines.extend(render_heatmap_section(report, width, ctx));
        }
    } else {
        let kpis = build_kpi_items(usage);
        lines.extend(render_kpi_strip(&kpis, width, ctx));

        let highlights = build_highlights_spec(report);
        if report.heatmap.is_empty() {
            lines.push(Vec::new());
            lines.extend(render_table(&highlights, width, ctx));
        } else {
            lines.push(Vec::new());
            if ctx.breakpoint == Breakpoint::Wide && width >= 60 {
                let left_w = ((width - PAIR_GAP_WIDTH) * 52 / 100).max(28);
                let right_w = width.saturating_sub(left_w + PAIR_GAP_WIDTH);
                let left_lines = render_heatmap_section(report, left_w, ctx);
                let right_lines = render_table(&highlights, right_w, ctx);
                lines.extend(zip_columns(&left_lines, &right_lines, left_w, ctx));
            } else {
                lines.extend(render_heatmap_section(report, width, ctx));
                lines.push(Vec::new());
                lines.extend(render_table(&highlights, width, ctx));
            }
        }

        if !usage.by_model.is_empty() {
            lines.push(Vec::new());
            let items: Vec<BarItem> = usage
                .by_model
                .iter()
                .take(TOP_MODELS_LIMIT)
                .map(|model| BarItem {
                    label: model.model.clone(),
                    value_label: format_tokens(model.total_tokens()),
                    share: (model.share_pct / 100.0).clamp(0.0, 1.0),
                    detail: Some(format!(
                        "{} · {} turns",
                        format_pct(model.share_pct),
                        model.turns
                    )),
                })
                .collect();
            lines.extend(render_bar_list("Top Models", &items, width, ctx));
        }
    }

    ViewTab {
        id: "overview".to_owned(),
        label: "Overview".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        lines: finalize_lines(lines),
    }
}

fn build_models_tab(
    range: StatsRange,
    usage: &UsageSummary,
    width: usize,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines: Vec<StyledLine> = Vec::new();
    if usage.by_model.is_empty() {
        lines.extend(render_notice(
            NoticeTone::Info,
            &format!("No model usage recorded for {}.", range.label()),
            width,
            ctx,
        ));
    } else {
        let bar_items: Vec<BarItem> = usage
            .by_model
            .iter()
            .map(|model| BarItem {
                label: model.model.clone(),
                value_label: format_tokens(model.total_tokens()),
                share: (model.share_pct / 100.0).clamp(0.0, 1.0),
                detail: Some(format_pct(model.share_pct)),
            })
            .collect();
        lines.extend(render_bar_list(
            "Token Share by Model",
            &bar_items,
            width,
            ctx,
        ));
        lines.push(Vec::new());
        let table = build_models_table_spec(usage);
        lines.extend(render_table(&table, width, ctx));
    }

    ViewTab {
        id: "models".to_owned(),
        label: "Models".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        lines: finalize_lines(lines),
    }
}

fn build_tools_tab(
    range: StatsRange,
    tools: &[ToolUsageSummary],
    width: usize,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines: Vec<StyledLine> = Vec::new();
    if tools.is_empty() {
        lines.extend(render_notice(
            NoticeTone::Info,
            &format!("No tool calls recorded for {}.", range.label()),
            width,
            ctx,
        ));
    } else {
        let bar_items: Vec<BarItem> = tools
            .iter()
            .map(|tool| BarItem {
                label: tool.tool_name.clone(),
                value_label: format_calls(tool.calls),
                share: (tool.share_pct / 100.0).clamp(0.0, 1.0),
                detail: Some(format_pct(tool.share_pct)),
            })
            .collect();
        lines.extend(render_bar_list("Tool Call Share", &bar_items, width, ctx));
        lines.push(Vec::new());

        let rows: Vec<Vec<String>> = tools
            .iter()
            .map(|tool| {
                vec![
                    tool.tool_name.clone(),
                    tool.calls.to_string(),
                    format_pct(tool.share_pct),
                    format_pct(tool.error_pct),
                    tool.avg_duration_ms
                        .map_or_else(|| "--".to_owned(), format_duration_ms),
                    tool.avg_output_bytes
                        .map_or_else(|| "--".to_owned(), format_bytes),
                ]
            })
            .collect();

        let total_calls: u64 = tools.iter().map(|t| t.calls).sum();
        let total_errors: u64 = tools.iter().map(|t| t.error_count).sum();
        let overall_err_pct = if total_calls > 0 {
            (u64_to_f64(total_errors) / u64_to_f64(total_calls)) * 100.0
        } else {
            0.0
        };
        let overall_avg_ms = weighted_mean(tools, |t| (t.calls, t.avg_duration_ms));
        let overall_avg_bytes = weighted_mean(tools, |t| (t.calls, t.avg_output_bytes));

        let table = TableSpec {
            title: Some("Tool Breakdown".to_owned()),
            show_header: true,
            columns: vec![
                TableCol::left("Tool", 0),
                TableCol::right("Calls", 0),
                TableCol::right("Share", 1),
                TableCol::right("Err %", 1),
                TableCol::right("Avg Time", 2),
                TableCol::right("Avg Out", 3),
            ],
            rows,
            row_swatches: Vec::new(),
            footer: Some(vec![
                "Total".to_owned(),
                total_calls.to_string(),
                format_pct(100.0),
                format_pct(overall_err_pct),
                overall_avg_ms.map_or_else(|| "--".to_owned(), format_duration_ms),
                overall_avg_bytes.map_or_else(|| "--".to_owned(), format_bytes),
            ]),
        };
        lines.extend(render_table(&table, width, ctx));
    }

    ViewTab {
        id: "tools".to_owned(),
        label: "Tools".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        lines: finalize_lines(lines),
    }
}

fn build_context_tab(
    session_context: Option<&SessionContextSnapshot>,
    width: usize,
    ctx: DrawCtx,
) -> ViewTab {
    let lines = match session_context {
        None => render_notice(
            NoticeTone::Info,
            "No active session context snapshot is available. Run /stats inside an interactive session to inspect live context window usage.",
            width,
            ctx,
        ),
        Some(snapshot) => build_context_lines(snapshot, width, ctx),
    };

    ViewTab {
        id: "context".to_owned(),
        label: "Context".to_owned(),
        scope_label: Some("Current session".to_owned()),
        filterable: false,
        lines: finalize_lines(lines),
    }
}

struct KpiItem {
    label: String,
    value: String,
    detail: Option<String>,
}

fn build_kpi_items(usage: &UsageSummary) -> Vec<KpiItem> {
    let turns_detail = if usage.error_turns > 0 {
        format!("{} turns · {} err", usage.turns, usage.error_turns)
    } else {
        format!("{} turns", usage.turns)
    };
    let tokens_detail = format!(
        "{} in · {} out",
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens)
    );
    let cache_value = usage
        .cache_hit_pct
        .map_or_else(|| "--".to_owned(), format_pct);
    let cache_detail = format!("{} read", format_tokens(usage.cache_read_tokens));
    let latency_detail = match (usage.avg_duration_ms, usage.avg_ttft_ms) {
        (Some(dur), Some(ttft)) => Some(format!(
            "avg {} · TTFT {}",
            format_duration_ms(dur),
            format_duration_ms(ttft)
        )),
        (Some(dur), None) => Some(format!("avg {}", format_duration_ms(dur))),
        (None, Some(ttft)) => Some(format!("TTFT {}", format_duration_ms(ttft))),
        (None, None) => None,
    };

    let fourth = if let Some(cost_micros) = usage.cost_micros {
        let detail = match (usage.output_tps, latency_detail) {
            (Some(tps), Some(lat)) => Some(format!("{tps:.1} tok/s · {lat}")),
            (Some(tps), None) => Some(format!("{tps:.1} tok/s")),
            (None, lat) => lat,
        };
        KpiItem {
            label: "Est. Cost".to_owned(),
            value: format_cost_usd(cost_micros),
            detail,
        }
    } else {
        KpiItem {
            label: "Output TPS".to_owned(),
            value: usage
                .output_tps
                .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1} tok/s")),
            detail: latency_detail,
        }
    };

    vec![
        KpiItem {
            label: "Sessions".to_owned(),
            value: usage.sessions.to_string(),
            detail: Some(turns_detail),
        },
        KpiItem {
            label: "Total Tokens".to_owned(),
            value: format_tokens(usage.total_tokens()),
            detail: Some(tokens_detail),
        },
        KpiItem {
            label: "Cache Hit Rate".to_owned(),
            value: cache_value,
            detail: Some(cache_detail),
        },
        fourth,
    ]
}

fn render_kpi_strip(items: &[KpiItem], width: usize, ctx: DrawCtx) -> Vec<StyledLine> {
    if items.is_empty() || width == 0 {
        return Vec::new();
    }
    let max_cols = match ctx.breakpoint {
        Breakpoint::Wide | Breakpoint::Medium => 4,
        Breakpoint::Narrow => 2,
    };
    let cols = items.len().min(max_cols).max(1);
    let sep = if ctx.breakpoint == Breakpoint::Wide {
        format!(" {} ", ctx.glyphs.rule_v)
    } else {
        format!("{} ", ctx.glyphs.rule_v)
    };
    let sep_w = sep.width();
    let total_sep_w = sep_w * cols.saturating_sub(1);
    let col_w = width.saturating_sub(total_sep_w) / cols;
    if col_w == 0 {
        return Vec::new();
    }

    let mut lines = Vec::new();
    for (row_idx, chunk) in items.chunks(cols).enumerate() {
        if row_idx > 0 {
            lines.push(Vec::new());
        }
        let show_detail = chunk.iter().any(|item| item.detail.is_some());
        let mut label_spans = Vec::new();
        let mut value_spans = Vec::new();
        let mut detail_spans = Vec::new();

        for (i, item) in chunk.iter().enumerate() {
            if i > 0 {
                label_spans.push(StyledSpan::styled(sep.clone(), ctx.theme.border));
                value_spans.push(StyledSpan::styled(sep.clone(), ctx.theme.border));
                if show_detail {
                    detail_spans.push(StyledSpan::styled(sep.clone(), ctx.theme.border));
                }
            }
            label_spans.push(StyledSpan::styled(
                pad_left(&item.label, col_w, ctx.glyphs.ascii),
                ctx.theme.muted,
            ));
            value_spans.push(StyledSpan::styled(
                pad_left(&item.value, col_w, ctx.glyphs.ascii),
                ctx.theme.fg.bold(),
            ));
            if show_detail {
                let detail = item.detail.as_deref().unwrap_or("");
                detail_spans.push(StyledSpan::styled(
                    pad_left(detail, col_w, ctx.glyphs.ascii),
                    ctx.theme.muted,
                ));
            }
        }

        lines.push(label_spans);
        lines.push(value_spans);
        if show_detail {
            lines.push(detail_spans);
        }
    }
    lines
}

fn render_heatmap_section(report: &StatsReport, width: usize, ctx: DrawCtx) -> Vec<StyledLine> {
    let active_days = report.heatmap.iter().filter(|day| day.value > 0).count();
    let subtitle = format!("{active_days} active days");
    render_heatmap(
        "Activity (last 24 weeks)",
        Some(&subtitle),
        &report.heatmap,
        "tokens",
        width,
        ctx,
    )
}

fn render_heatmap(
    title: &str,
    subtitle: Option<&str>,
    days: &[DailyActivity],
    metric_label: &str,
    width: usize,
    ctx: DrawCtx,
) -> Vec<StyledLine> {
    let mut lines = vec![section_heading(title, subtitle, width, ctx)];
    if days.is_empty() {
        lines.push(vec![StyledSpan::styled(
            "No activity data.",
            ctx.theme.muted,
        )]);
        return lines;
    }

    let weeks = build_heatmap_weeks(days);
    let max_weeks = width.saturating_sub(HEATMAP_GUTTER_WIDTH) / 2;
    let visible_weeks = if max_weeks == 0 {
        &weeks[weeks.len().saturating_sub(1)..]
    } else if weeks.len() > max_weeks {
        &weeks[weeks.len() - max_weeks..]
    } else {
        &weeks[..]
    };

    if let Some(month_line) = build_month_header(visible_weeks, width, ctx) {
        lines.push(month_line);
    }

    let day_labels = ["Mon ", "    ", "Wed ", "    ", "Fri ", "    ", "    "];
    for (dow, label) in day_labels.iter().enumerate() {
        let mut spans = vec![StyledSpan::styled(*label, ctx.theme.muted)];
        for (week_idx, week) in visible_weeks.iter().enumerate() {
            if week_idx > 0 {
                spans.push(StyledSpan::raw(" "));
            }
            if let Some(day) = week.slots[dow] {
                let level = usize::from(day.level.min(4));
                let glyph = ctx.glyphs.heatmap_levels[level];
                spans.push(StyledSpan::styled(
                    glyph,
                    heatmap_level_style(level, ctx.theme),
                ));
            } else {
                spans.push(StyledSpan::raw(" "));
            }
        }
        lines.push(spans);
    }

    let mut legend_spans = vec![StyledSpan::styled("Less ", ctx.theme.muted)];
    for (level, glyph) in ctx.glyphs.heatmap_levels.iter().enumerate() {
        if level > 0 {
            legend_spans.push(StyledSpan::raw(" "));
        }
        legend_spans.push(StyledSpan::styled(
            *glyph,
            heatmap_level_style(level, ctx.theme),
        ));
    }
    legend_spans.push(StyledSpan::styled(" More", ctx.theme.muted));
    if !metric_label.is_empty() {
        let suffix = format!(" ({metric_label})");
        let used: usize = legend_spans.iter().map(StyledSpan::width).sum();
        if used + suffix.width() <= width {
            legend_spans.push(StyledSpan::styled(suffix, ctx.theme.muted));
        }
    }
    lines.push(legend_spans);
    lines
}

struct HeatmapWeek<'a> {
    month: Option<u32>,
    slots: [Option<&'a DailyActivity>; 7],
}

fn build_heatmap_weeks(days: &[DailyActivity]) -> Vec<HeatmapWeek<'_>> {
    let mut weeks: Vec<HeatmapWeek<'_>> = Vec::new();
    let mut current_week_index: Option<i64> = None;

    for (idx, day) in days.iter().enumerate() {
        let (week_key, dow, month) = if let Some((year, month, dom)) = parse_iso_date(&day.date) {
            let ordinal = days_from_civil(year, month, dom);
            let dow = usize::try_from((ordinal + 3).rem_euclid(7)).unwrap_or(0);
            let week_key = (ordinal - i64::try_from(dow).unwrap_or(0)).div_euclid(7);
            (week_key, dow, Some(month))
        } else {
            let week_key = i64::try_from(idx / 7).unwrap_or(0);
            (week_key, idx % 7, None)
        };

        if current_week_index != Some(week_key) {
            weeks.push(HeatmapWeek {
                month,
                slots: [None; 7],
            });
            current_week_index = Some(week_key);
        }
        if let Some(week) = weeks.last_mut() {
            if week.month.is_none() {
                week.month = month;
            }
            week.slots[dow] = Some(day);
        }
    }
    weeks
}

fn build_month_header(weeks: &[HeatmapWeek<'_>], width: usize, ctx: DrawCtx) -> Option<StyledLine> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if !weeks.iter().any(|week| week.month.is_some()) {
        return None;
    }

    let mut header = " ".repeat(HEATMAP_GUTTER_WIDTH);
    let mut prev_month = None;
    for (week_idx, week) in weeks.iter().enumerate() {
        let target_col = HEATMAP_GUTTER_WIDTH + week_idx * 2;
        if let Some(month) = week.month
            && prev_month != Some(month)
            && let Some(label) = MONTHS.get(usize::try_from(month.saturating_sub(1)).unwrap_or(12))
            && header.len() <= target_col
            && target_col + label.len() <= width
        {
            while header.len() < target_col {
                header.push(' ');
            }
            header.push_str(label);
            prev_month = Some(month);
        }
    }

    if header.trim().is_empty() {
        None
    } else {
        Some(vec![StyledSpan::styled(header, ctx.theme.muted)])
    }
}

fn parse_iso_date(date: &str) -> Option<(i32, u32, u32)> {
    let mut parts = date.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

const fn heatmap_level_style(level: usize, theme: RenderTheme) -> Style {
    match level {
        0 => theme.muted,
        1 => theme.border_focused.fg_only(),
        2 => theme.link.fg_only(),
        3 => theme.ok.fg_only(),
        _ => theme.ok.fg_only().bold(),
    }
}

fn zip_columns(
    left: &[StyledLine],
    right: &[StyledLine],
    left_width: usize,
    ctx: DrawCtx,
) -> Vec<StyledLine> {
    let row_count = left.len().max(right.len());
    let gap = format!(" {} ", ctx.glyphs.rule_v);
    let mut out = Vec::with_capacity(row_count);

    for row in 0..row_count {
        let mut spans: StyledLine = Vec::new();
        let left_used = if let Some(line) = left.get(row) {
            let mut w = 0usize;
            for span in line {
                w += span.width();
                spans.push(span.clone());
            }
            w
        } else {
            0
        };
        if left_used < left_width {
            spans.push(StyledSpan::raw(" ".repeat(left_width - left_used)));
        }
        spans.push(StyledSpan::styled(gap.clone(), ctx.theme.border));
        if let Some(line) = right.get(row) {
            spans.extend(line.iter().cloned());
        }
        out.push(spans);
    }
    out
}

struct BarItem {
    label: String,
    value_label: String,
    share: f64,
    detail: Option<String>,
}

fn render_bar_list(title: &str, items: &[BarItem], width: usize, ctx: DrawCtx) -> Vec<StyledLine> {
    let mut lines = vec![section_heading(title, None, width, ctx)];
    if items.is_empty() || width == 0 {
        lines.push(vec![StyledSpan::styled("No items.", ctx.theme.muted)]);
        return lines;
    }

    let val_w = items
        .iter()
        .map(|item| item.value_label.width())
        .max()
        .unwrap_or(0)
        .min(width / 3);
    let show_detail = width >= 48 && items.iter().any(|item| item.detail.is_some());
    let detail_w = if show_detail {
        items
            .iter()
            .filter_map(|item| item.detail.as_deref())
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(0)
            .min(width / 4)
    } else {
        0
    };
    let natural_label_w = items
        .iter()
        .map(|item| item.label.width())
        .max()
        .unwrap_or(0);
    let label_cap = (width * 38 / 100).clamp(8, 28);
    let label_w = natural_label_w.min(label_cap);

    let detail_extra = if detail_w > 0 { 2 + detail_w } else { 0 };
    let fixed_w = label_w + 2 + 2 + val_w + detail_extra;
    let bar_w = width.saturating_sub(fixed_w).max(4);
    let effective_label_w = if fixed_w + 4 > width {
        width.saturating_sub(val_w + detail_extra + 8).max(4)
    } else {
        label_w
    };

    for item in items {
        let share = if item.share.is_finite() {
            item.share.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut filled = rounded_share_cells(share, bar_w);
        if share > 0.0 && filled == 0 && bar_w > 0 {
            filled = 1;
        }
        let empty = bar_w.saturating_sub(filled);

        let mut spans = vec![
            StyledSpan::styled(
                pad_left(&item.label, effective_label_w, ctx.glyphs.ascii),
                ctx.theme.fg,
            ),
            StyledSpan::raw("  "),
            StyledSpan::styled(
                ctx.glyphs.bar_filled.repeat(filled),
                ctx.theme.accent.fg_only(),
            ),
            StyledSpan::styled(ctx.glyphs.bar_empty.repeat(empty), ctx.theme.muted),
            StyledSpan::raw("  "),
            StyledSpan::styled(
                pad_right(&item.value_label, val_w, ctx.glyphs.ascii),
                ctx.theme.fg,
            ),
        ];

        if detail_w > 0 {
            let detail = item.detail.as_deref().unwrap_or("");
            spans.push(StyledSpan::raw("  "));
            spans.push(StyledSpan::styled(
                pad_right(detail, detail_w, ctx.glyphs.ascii),
                ctx.theme.muted,
            ));
        }

        lines.push(spans);
    }
    lines
}

#[derive(Clone, Copy)]
enum ColAlign {
    Left,
    Right,
}

struct TableCol {
    header: &'static str,
    align: ColAlign,
    priority: u8,
}

impl TableCol {
    const fn left(header: &'static str, priority: u8) -> Self {
        Self {
            header,
            align: ColAlign::Left,
            priority,
        }
    }

    const fn right(header: &'static str, priority: u8) -> Self {
        Self {
            header,
            align: ColAlign::Right,
            priority,
        }
    }
}

struct TableSpec {
    title: Option<String>,
    show_header: bool,
    columns: Vec<TableCol>,
    rows: Vec<Vec<String>>,
    row_swatches: Vec<Option<(&'static str, Style)>>,
    footer: Option<Vec<String>>,
}

fn build_highlights_spec(report: &StatsReport) -> TableSpec {
    let mut rows = vec![
        vec![
            "Current streak".to_owned(),
            format_days(report.current_streak_days),
        ],
        vec![
            "Longest streak".to_owned(),
            format_days(report.longest_streak_days),
        ],
    ];
    if let Some((date, tokens)) = &report.peak_day {
        rows.push(vec![
            "Peak day".to_owned(),
            format!("{date} ({} tokens)", format_tokens(*tokens)),
        ]);
    }
    if let Some((model, share)) = &report.favorite_model {
        rows.push(vec![
            "Favorite model".to_owned(),
            format!("{model} ({})", format_pct(*share)),
        ]);
    }
    if let Some(avg_ms) = report.usage.avg_duration_ms {
        let value = match report.usage.avg_ttft_ms {
            Some(ttft) => format!(
                "{} (TTFT {})",
                format_duration_ms(avg_ms),
                format_duration_ms(ttft)
            ),
            None => format_duration_ms(avg_ms),
        };
        rows.push(vec!["Avg turn latency".to_owned(), value]);
    }

    TableSpec {
        title: Some("Highlights".to_owned()),
        show_header: false,
        columns: vec![TableCol::left("Metric", 0), TableCol::right("Value", 0)],
        rows,
        row_swatches: Vec::new(),
        footer: None,
    }
}

fn build_models_table_spec(usage: &UsageSummary) -> TableSpec {
    let rows = usage
        .by_model
        .iter()
        .map(|model| {
            vec![
                model.model.clone(),
                model.turns.to_string(),
                format_tokens(model.input_tokens),
                format_tokens(model.output_tokens),
                model
                    .cache_hit_pct
                    .map_or_else(|| "--".to_owned(), format_pct),
                model
                    .output_tps
                    .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1}")),
                model
                    .cost_micros
                    .map_or_else(|| "--".to_owned(), format_cost_usd),
            ]
        })
        .collect();

    let footer = vec![
        "Total".to_owned(),
        usage.turns.to_string(),
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens),
        usage
            .cache_hit_pct
            .map_or_else(|| "--".to_owned(), format_pct),
        usage
            .output_tps
            .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1}")),
        usage
            .cost_micros
            .map_or_else(|| "--".to_owned(), format_cost_usd),
    ];

    TableSpec {
        title: Some("Model Breakdown".to_owned()),
        show_header: true,
        columns: vec![
            TableCol::left("Model", 0),
            TableCol::right("Turns", 1),
            TableCol::right("In", 0),
            TableCol::right("Out", 0),
            TableCol::right("Cache %", 2),
            TableCol::right("TPS", 3),
            TableCol::right("Est. Cost", 2),
        ],
        rows,
        row_swatches: Vec::new(),
        footer: Some(footer),
    }
}

fn render_table(spec: &TableSpec, width: usize, ctx: DrawCtx) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    if let Some(title) = spec.title.as_deref()
        && !title.is_empty()
    {
        lines.push(section_heading(title, None, width, ctx));
    }
    if spec.columns.is_empty() || width == 0 {
        return lines;
    }

    let max_priority = match ctx.breakpoint {
        Breakpoint::Wide => u8::MAX,
        Breakpoint::Medium => 2,
        Breakpoint::Narrow => 1,
    };
    let mut visible: Vec<usize> = spec
        .columns
        .iter()
        .enumerate()
        .filter(|(_, col)| col.priority <= max_priority)
        .map(|(idx, _)| idx)
        .collect();
    if visible.is_empty()
        && let Some(min_priority) = spec.columns.iter().map(|col| col.priority).min()
    {
        visible = spec
            .columns
            .iter()
            .enumerate()
            .filter(|(_, col)| col.priority == min_priority)
            .map(|(idx, _)| idx)
            .collect();
    }

    let swatch_pad: usize = if spec.row_swatches.is_empty() { 0 } else { 2 };
    let col_widths = compute_table_widths(
        &visible,
        &spec.columns,
        &spec.rows,
        spec.footer.as_deref(),
        swatch_pad,
        width,
    );
    let total_table_w: usize =
        col_widths.iter().sum::<usize>() + TABLE_COL_GAP * col_widths.len().saturating_sub(1);

    if spec.show_header {
        let header_cells: Vec<&str> = visible
            .iter()
            .map(|&idx| spec.columns[idx].header)
            .collect();
        lines.push(format_table_row(
            &visible,
            &spec.columns,
            &col_widths,
            &header_cells,
            None,
            ctx.theme.muted,
            ctx.glyphs.ascii,
        ));
    }

    let rule: String = std::iter::repeat_n(ctx.glyphs.rule_h, total_table_w.min(width)).collect();
    lines.push(vec![StyledSpan::styled(
        rule.clone(),
        ctx.theme.table_border,
    )]);

    if spec.rows.is_empty() {
        lines.push(vec![StyledSpan::styled("No rows.", ctx.theme.muted)]);
    } else {
        for (row_idx, row) in spec.rows.iter().enumerate() {
            let cells: Vec<&str> = visible
                .iter()
                .map(|&idx| row.get(idx).map_or("", String::as_str))
                .collect();
            let swatch = spec.row_swatches.get(row_idx).copied().flatten();
            lines.push(format_table_row(
                &visible,
                &spec.columns,
                &col_widths,
                &cells,
                swatch,
                ctx.theme.fg,
                ctx.glyphs.ascii,
            ));
        }
    }

    if let Some(footer_row) = spec.footer.as_deref() {
        lines.push(vec![StyledSpan::styled(rule, ctx.theme.table_border)]);
        let cells: Vec<&str> = visible
            .iter()
            .map(|&idx| footer_row.get(idx).map_or("", String::as_str))
            .collect();
        lines.push(format_table_row(
            &visible,
            &spec.columns,
            &col_widths,
            &cells,
            None,
            ctx.theme.fg.bold(),
            ctx.glyphs.ascii,
        ));
    }

    lines
}

fn compute_table_widths(
    visible: &[usize],
    columns: &[TableCol],
    rows: &[Vec<String>],
    footer: Option<&[String]>,
    first_col_swatch_pad: usize,
    max_width: usize,
) -> Vec<usize> {
    let mut widths: Vec<usize> = visible
        .iter()
        .enumerate()
        .map(|(pos, &idx)| {
            let extra = if pos == 0 { first_col_swatch_pad } else { 0 };
            let mut w = columns[idx].header.width();
            for row in rows {
                if let Some(cell) = row.get(idx) {
                    w = w.max(cell.width() + extra);
                }
            }
            if let Some(footer_row) = footer
                && let Some(cell) = footer_row.get(idx)
            {
                w = w.max(cell.width());
            }
            w.max(1)
        })
        .collect();

    let gap_total = TABLE_COL_GAP * widths.len().saturating_sub(1);
    let budget = max_width.saturating_sub(gap_total);
    let mut total: usize = widths.iter().sum();

    while total > budget {
        let Some((widest_idx, &widest_w)) = widths.iter().enumerate().max_by_key(|&(_, w)| *w)
        else {
            break;
        };
        if widest_w <= TABLE_MIN_COL_WIDTH {
            if widest_w <= 1 {
                break;
            }
            widths[widest_idx] -= 1;
            total -= 1;
            continue;
        }
        let excess = total - budget;
        let reducible = widest_w - TABLE_MIN_COL_WIDTH;
        let shrink = excess.min(reducible).max(1);
        widths[widest_idx] -= shrink;
        total -= shrink;
    }

    widths
}

fn format_table_row(
    visible: &[usize],
    columns: &[TableCol],
    col_widths: &[usize],
    cells: &[&str],
    first_col_swatch: Option<(&'static str, Style)>,
    style: Style,
    ascii: bool,
) -> StyledLine {
    let mut spans = Vec::with_capacity(visible.len() * 2 + 2);
    for (pos, (&col_idx, &col_w)) in visible.iter().zip(col_widths.iter()).enumerate() {
        if pos > 0 {
            spans.push(StyledSpan::raw("  "));
        }
        let raw = cells.get(pos).copied().unwrap_or("");
        if pos == 0
            && let Some((glyph, glyph_style)) = first_col_swatch
        {
            let swatch_w = glyph.width() + 1;
            let text_w = col_w.saturating_sub(swatch_w);
            spans.push(StyledSpan::styled(glyph, glyph_style));
            spans.push(StyledSpan::raw(" "));
            spans.push(StyledSpan::styled(pad_left(raw, text_w, ascii), style));
            continue;
        }
        let formatted = match columns[col_idx].align {
            ColAlign::Left => pad_left(raw, col_w, ascii),
            ColAlign::Right => pad_right(raw, col_w, ascii),
        };
        spans.push(StyledSpan::styled(formatted, style));
    }
    spans
}

#[derive(Clone, Copy)]
enum MeterStatus {
    Healthy,
    Caution,
    NearLimit,
}

#[derive(Clone, Copy)]
enum MeterTone {
    Primary,
    Accent,
    Success,
    Warning,
    Error,
    Muted,
}

struct MeterSegment {
    value: u64,
    tone: MeterTone,
}

struct ContextMetrics {
    used: u64,
    total: u64,
    free: u64,
    fill_pct: Option<f64>,
    status: MeterStatus,
    conversation_tokens: u64,
    tool_defs_detail: String,
    conversation_detail: String,
    tool_out_detail: String,
}

impl ContextMetrics {
    fn from_snapshot(ctx: &SessionContextSnapshot) -> Self {
        let used = ctx.latest_context_tokens;
        let total = ctx.context_window.unwrap_or(used);
        let free = total.saturating_sub(used);
        let fill_pct = ctx
            .context_window
            .filter(|&w| w > 0)
            .map(|w| (u64_to_f64(used) / u64_to_f64(w)) * 100.0);
        let status = match fill_pct {
            Some(pct) if pct > 80.0 => MeterStatus::NearLimit,
            Some(pct) if pct >= 60.0 => MeterStatus::Caution,
            _ => MeterStatus::Healthy,
        };
        let conversation_tokens = ctx
            .user_tokens
            .saturating_add(ctx.assistant_tokens)
            .saturating_add(ctx.compaction_summary_tokens)
            .saturating_add(ctx.attachment_tokens);
        let tool_defs_detail = if ctx.deferred_tools_loaded > 0 {
            format!(
                "{} tools ({} deferred loaded)",
                ctx.tool_count, ctx.deferred_tools_loaded
            )
        } else {
            format!("{} tools", ctx.tool_count)
        };
        let conversation_detail = format!(
            "{} user · {} assistant",
            ctx.user_turns, ctx.assistant_messages
        );
        let tool_out_detail = match &ctx.largest_tool_output {
            Some((name, tokens)) => format!(
                "{} results · largest: {name} ({})",
                ctx.tool_result_count,
                format_tokens(*tokens)
            ),
            None => format!("{} results", ctx.tool_result_count),
        };

        Self {
            used,
            total,
            free,
            fill_pct,
            status,
            conversation_tokens,
            tool_defs_detail,
            conversation_detail,
            tool_out_detail,
        }
    }
}

fn build_context_lines(
    snapshot: &SessionContextSnapshot,
    width: usize,
    ctx: DrawCtx,
) -> Vec<StyledLine> {
    let m = ContextMetrics::from_snapshot(snapshot);
    let segments = build_context_meter_segments(snapshot, &m);
    let mut lines = render_context_meter(snapshot, &m, &segments, width, ctx);
    lines.push(Vec::new());
    let table = build_context_table_spec(snapshot, &m, &segments, ctx);
    lines.extend(render_table(&table, width, ctx));
    lines.push(Vec::new());
    let (tone, text) = match m.status {
        MeterStatus::NearLimit => (
            NoticeTone::Warning,
            "Context is near capacity. Run /compact [focus] to summarize history or /clear to reset.",
        ),
        MeterStatus::Caution => (
            NoticeTone::Tip,
            "Context usage is elevated. Run /compact [focus] to reclaim space or /clear to reset.",
        ),
        MeterStatus::Healthy => (
            NoticeTone::Tip,
            "Context usage is healthy. Run /compact [focus] to trim older history or /clear to reset.",
        ),
    };
    lines.extend(render_notice(tone, text, width, ctx));
    lines
}

fn build_context_meter_segments(
    snapshot: &SessionContextSnapshot,
    m: &ContextMetrics,
) -> Vec<MeterSegment> {
    let mut segments = vec![
        MeterSegment {
            value: snapshot.system_tokens,
            tone: MeterTone::Primary,
        },
        MeterSegment {
            value: snapshot.tool_schema_tokens,
            tone: MeterTone::Accent,
        },
        MeterSegment {
            value: m.conversation_tokens,
            tone: MeterTone::Success,
        },
        MeterSegment {
            value: snapshot.tool_output_tokens,
            tone: MeterTone::Warning,
        },
        MeterSegment {
            value: snapshot.reasoning_tokens,
            tone: MeterTone::Error,
        },
    ];
    if snapshot.context_window.is_some() {
        segments.push(MeterSegment {
            value: m.free,
            tone: MeterTone::Muted,
        });
    }
    segments
}

fn render_context_meter(
    snapshot: &SessionContextSnapshot,
    m: &ContextMetrics,
    segments: &[MeterSegment],
    width: usize,
    ctx: DrawCtx,
) -> Vec<StyledLine> {
    let model_label = match &snapshot.provider {
        Some(provider) => format!("{} ({provider})", snapshot.model),
        None => snapshot.model.clone(),
    };

    let (status_label, status_style) = match m.status {
        MeterStatus::Healthy => ("Healthy", ctx.theme.ok),
        MeterStatus::Caution => ("Caution", ctx.theme.warn),
        MeterStatus::NearLimit => ("Near limit", ctx.theme.error),
    };
    let summary = match m.fill_pct {
        Some(pct) => format!(
            "{} ({} / {})",
            format_pct(pct.clamp(0.0, 999.9)),
            format_context_tokens(m.used),
            format_context_capacity(m.total)
        ),
        None => format!("{} used (window unknown)", format_context_tokens(m.used)),
    };

    let mut lines = Vec::new();
    let mut header_spans = vec![
        StyledSpan::styled("Context Window", ctx.theme.heading),
        StyledSpan::styled(format!("{}{model_label}", ctx.glyphs.sep), ctx.theme.muted),
    ];
    let left_w: usize = header_spans.iter().map(StyledSpan::width).sum();
    let badge_text = format!("[{status_label}]");
    let right_w = badge_text.width() + 1 + summary.width();
    if left_w + 2 + right_w <= width {
        header_spans.push(StyledSpan::raw(" ".repeat(width - left_w - right_w)));
        header_spans.push(StyledSpan::styled(badge_text, status_style));
        header_spans.push(StyledSpan::raw(" "));
        header_spans.push(StyledSpan::styled(summary, ctx.theme.fg));
        lines.push(header_spans);
    } else {
        lines.push(section_heading(
            "Context Window",
            Some(&model_label),
            width,
            ctx,
        ));
        lines.push(vec![
            StyledSpan::styled(badge_text, status_style),
            StyledSpan::raw(" "),
            StyledSpan::styled(
                truncate_to_width(
                    &summary,
                    width.saturating_sub(status_label.len() + 3),
                    ctx.glyphs.ascii,
                ),
                ctx.theme.fg,
            ),
        ]);
    }

    if let Some(threshold) = snapshot.auto_compact_threshold_pct.map(f64::from) {
        lines.push(render_meter_threshold(threshold, width, ctx));
    }
    lines.push(render_meter_bar(
        m.total,
        m.used,
        status_style,
        segments,
        width,
        ctx,
    ));
    lines
}

fn render_meter_threshold(threshold: f64, width: usize, ctx: DrawCtx) -> StyledLine {
    if width == 0 {
        return Vec::new();
    }
    let clamped = threshold.clamp(0.0, 100.0);
    let marker_col = rounded_share_cells(clamped / 100.0, width.saturating_sub(1));
    let label = format!("auto-compact {clamped:.0}%");
    let marker = ctx.glyphs.threshold_marker;
    let marker_w = marker.width();
    if marker_col + marker_w + 1 + label.width() <= width {
        vec![
            StyledSpan::raw(" ".repeat(marker_col)),
            StyledSpan::styled(marker, ctx.theme.warn),
            StyledSpan::raw(" "),
            StyledSpan::styled(label, ctx.theme.muted),
        ]
    } else if marker_col > label.width() {
        vec![
            StyledSpan::raw(" ".repeat(marker_col - label.width() - 1)),
            StyledSpan::styled(label, ctx.theme.muted),
            StyledSpan::raw(" "),
            StyledSpan::styled(marker, ctx.theme.warn),
        ]
    } else {
        vec![
            StyledSpan::raw(" ".repeat(marker_col)),
            StyledSpan::styled(marker, ctx.theme.warn),
        ]
    }
}

fn render_meter_bar(
    total: u64,
    used: u64,
    status_style: Style,
    segments: &[MeterSegment],
    width: usize,
    ctx: DrawCtx,
) -> StyledLine {
    let mut bar_spans = Vec::new();
    let mut filled_cells = 0usize;
    if total > 0 && !segments.is_empty() {
        for (idx, seg) in segments.iter().enumerate() {
            let seg_share = ratio_f64(seg.value, total).clamp(0.0, 1.0);
            let mut cells = rounded_share_cells(seg_share, width);
            if seg.value > 0 && cells == 0 && filled_cells < width {
                cells = 1;
            }
            cells = cells.min(width.saturating_sub(filled_cells));
            if cells > 0 {
                let glyph = ctx.glyphs.meter_segments[idx % ctx.glyphs.meter_segments.len()];
                bar_spans.push(StyledSpan::styled(
                    glyph.repeat(cells),
                    meter_tone_style(seg.tone, ctx.theme),
                ));
                filled_cells += cells;
            }
        }
    } else if total > 0 {
        let used_share = ratio_f64(used, total).clamp(0.0, 1.0);
        filled_cells = rounded_share_cells(used_share, width);
        if used > 0 && filled_cells == 0 {
            filled_cells = 1;
        }
        if filled_cells > 0 {
            bar_spans.push(StyledSpan::styled(
                ctx.glyphs.meter_segments[0].repeat(filled_cells),
                status_style,
            ));
        }
    }
    let free_cells = width.saturating_sub(filled_cells);
    if free_cells > 0 {
        bar_spans.push(StyledSpan::styled(
            ctx.glyphs.meter_empty.repeat(free_cells),
            ctx.theme.muted,
        ));
    }
    bar_spans
}

const fn meter_tone_style(tone: MeterTone, theme: RenderTheme) -> Style {
    match tone {
        MeterTone::Primary => theme.title.fg_only(),
        MeterTone::Accent => theme.accent.fg_only(),
        MeterTone::Success => theme.ok.fg_only(),
        MeterTone::Warning => theme.warn.fg_only(),
        MeterTone::Error => theme.error.fg_only(),
        MeterTone::Muted => theme.muted.fg_only(),
    }
}

fn build_context_table_spec(
    snapshot: &SessionContextSnapshot,
    m: &ContextMetrics,
    segments: &[MeterSegment],
    ctx: DrawCtx,
) -> TableSpec {
    let share_denom = if m.total > 0 { m.total } else { m.used };
    let share_cell = |tokens: u64| {
        if share_denom > 0 {
            format_pct((u64_to_f64(tokens) / u64_to_f64(share_denom)) * 100.0)
        } else {
            "0.0%".to_owned()
        }
    };

    let row_swatches: Vec<Option<(&'static str, Style)>> = segments
        .iter()
        .enumerate()
        .map(|(idx, seg)| {
            let glyph = ctx.glyphs.meter_segments[idx % ctx.glyphs.meter_segments.len()];
            Some((glyph, meter_tone_style(seg.tone, ctx.theme)))
        })
        .collect();

    let mut rows = vec![
        vec![
            "System prompt".to_owned(),
            format_context_tokens(snapshot.system_tokens),
            share_cell(snapshot.system_tokens),
            "Active system prompt".to_owned(),
        ],
        vec![
            "Tool definitions".to_owned(),
            format_context_tokens(snapshot.tool_schema_tokens),
            share_cell(snapshot.tool_schema_tokens),
            m.tool_defs_detail.clone(),
        ],
        vec![
            "Conversation messages".to_owned(),
            format_context_tokens(m.conversation_tokens),
            share_cell(m.conversation_tokens),
            m.conversation_detail.clone(),
        ],
        vec![
            "Tool outputs".to_owned(),
            format_context_tokens(snapshot.tool_output_tokens),
            share_cell(snapshot.tool_output_tokens),
            m.tool_out_detail.clone(),
        ],
        vec![
            "Reasoning / thinking".to_owned(),
            format_context_tokens(snapshot.reasoning_tokens),
            share_cell(snapshot.reasoning_tokens),
            "Reasoning blocks".to_owned(),
        ],
    ];
    if snapshot.context_window.is_some() {
        rows.push(vec![
            "Free space".to_owned(),
            format_context_tokens(m.free),
            share_cell(m.free),
            "Remaining context window".to_owned(),
        ]);
    }

    TableSpec {
        title: Some("Context Breakdown".to_owned()),
        show_header: true,
        columns: vec![
            TableCol::left("Category", 0),
            TableCol::right("Tokens", 0),
            TableCol::right("Share", 1),
            TableCol::left("Details", 2),
        ],
        rows,
        row_swatches,
        footer: Some(vec![
            "Total Used".to_owned(),
            format_context_tokens(m.used),
            m.fill_pct.map_or_else(|| "--".to_owned(), format_pct),
            snapshot.context_window.map_or_else(
                || "Window size unknown".to_owned(),
                |w| format!("of {} window", format_context_capacity(w)),
            ),
        ]),
    }
}

#[derive(Clone, Copy)]
enum NoticeTone {
    Info,
    Tip,
    Warning,
}

fn render_notice(tone: NoticeTone, text: &str, width: usize, ctx: DrawCtx) -> Vec<StyledLine> {
    let (icon, style) = match tone {
        NoticeTone::Info => (ctx.glyphs.notice_info, ctx.theme.info),
        NoticeTone::Tip => (ctx.glyphs.notice_tip, ctx.theme.ok),
        NoticeTone::Warning => (ctx.glyphs.notice_warning, ctx.theme.warn),
    };
    let prefix = format!("{}{icon} ", ctx.glyphs.notice_bar);
    let cont_prefix = format!(
        "{}{}",
        ctx.glyphs.notice_bar,
        " ".repeat(icon.width().saturating_add(1))
    );
    let body_w = width.saturating_sub(prefix.width()).max(8);
    let wrapped = wrap_words(text, body_w);
    if wrapped.is_empty() {
        return vec![vec![StyledSpan::styled(prefix, style)]];
    }
    wrapped
        .into_iter()
        .enumerate()
        .map(|(idx, line)| {
            let lead = if idx == 0 {
                prefix.clone()
            } else {
                cont_prefix.clone()
            };
            vec![
                StyledSpan::styled(lead, style),
                StyledSpan::styled(line, ctx.theme.fg),
            ]
        })
        .collect()
}

fn section_heading(title: &str, subtitle: Option<&str>, width: usize, ctx: DrawCtx) -> StyledLine {
    let mut spans = vec![StyledSpan::styled(
        truncate_to_width(title, width, ctx.glyphs.ascii),
        ctx.theme.heading,
    )];
    if let Some(sub) = subtitle
        && !sub.is_empty()
    {
        let sep = ctx.glyphs.sep;
        let used = spans[0].width();
        let rem = width.saturating_sub(used + sep.width());
        if rem >= 3 {
            spans.push(StyledSpan::styled(sep, ctx.theme.muted));
            spans.push(StyledSpan::styled(
                truncate_to_width(sub, rem, ctx.glyphs.ascii),
                ctx.theme.muted,
            ));
        }
    }
    spans
}

fn weighted_mean<T>(items: &[T], extract: impl Fn(&T) -> (u64, Option<f64>)) -> Option<f64> {
    let mut weight_sum: u64 = 0;
    let mut weighted_total: f64 = 0.0;
    for item in items {
        let (weight, value) = extract(item);
        if let Some(v) = value
            && weight > 0
        {
            weight_sum = weight_sum.saturating_add(weight);
            weighted_total += v * u64_to_f64(weight);
        }
    }
    if weight_sum == 0 {
        None
    } else {
        Some(weighted_total / u64_to_f64(weight_sum))
    }
}

fn format_context_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else {
        format!("{:.1}K", u64_to_f64(tokens) / 1_000.0)
    }
}

fn format_context_capacity(tokens: u64) -> String {
    if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}K", tokens / 1_000)
    } else {
        format_context_tokens(tokens)
    }
}

fn format_days(days: u64) -> String {
    if days == 1 {
        "1 day".to_owned()
    } else {
        format!("{days} days")
    }
}

fn format_calls(calls: u64) -> String {
    if calls == 1 {
        "1 call".to_owned()
    } else {
        format!("{calls} calls")
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display percentage and bar-width ratios do not require >52-bit precision"
)]
fn ratio_f64(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "share is clamped to 0.0..=1.0 and product is bounded by width"
)]
fn rounded_share_cells(share: f64, width: usize) -> usize {
    let clamped = share.clamp(0.0, 1.0);
    ((clamped * width as f64).round() as usize).min(width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ModelUsageSummary;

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
                reasoning_tokens: 5_000,
                cache_hit_pct: Some(38.1),
                avg_duration_ms: Some(1_850.0),
                avg_ttft_ms: Some(320.0),
                output_tps: Some(45.2),
                cost_micros: Some(1_250_000),
                by_model: vec![ModelUsageSummary {
                    model: "test-model".to_owned(),
                    provider: "test-provider".to_owned(),
                    turns: 12,
                    share_pct: 100.0,
                    input_tokens: 120_000,
                    output_tokens: 30_000,
                    cache_read_tokens: 80_000,
                    cache_write_tokens: 10_000,
                    reasoning_tokens: 5_000,
                    cache_hit_pct: Some(38.1),
                    avg_duration_ms: Some(1_850.0),
                    output_tps: Some(45.2),
                    cost_micros: Some(1_250_000),
                }],
            },
            tools: vec![ToolUsageSummary {
                tool_name: "read".to_owned(),
                calls: 9,
                share_pct: 100.0,
                error_count: 0,
                error_pct: 0.0,
                avg_duration_ms: Some(14.0),
                avg_output_bytes: Some(2_048.0),
            }],
            heatmap: vec![DailyActivity {
                date: "2026-12-01".to_owned(),
                value: 15_000,
                level: 3,
            }],
            current_streak_days: 3,
            longest_streak_days: 5,
            peak_day: Some(("2026-12-01".to_owned(), 15_000)),
            favorite_model: Some(("test-model".to_owned(), 100.0)),
        }
    }

    #[test]
    fn build_stats_view_emits_four_tabs_and_all_four_timeframe_filters() {
        let report = sample_report();
        let snapshot = SessionContextSnapshot {
            model: "test-model".to_owned(),
            provider: Some("test-provider".to_owned()),
            context_window: Some(200_000),
            latest_context_tokens: 50_000,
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
        };

        let view = build_stats_view(
            StatsRange::Month,
            &report,
            Some(&snapshot),
            &RenderContext::default(),
        );
        assert_eq!(view.title, "Stats");
        assert_eq!(view.active_filter.as_deref(), Some("30d"));
        let filter_ids: Vec<&str> = view.filters.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(filter_ids, vec!["24h", "7d", "30d", "all"]);
        assert_eq!(view.tabs.len(), 4);

        let overview_plain: String = view.tabs[0]
            .lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(overview_plain.contains("Sessions"));
        assert!(overview_plain.contains("Highlights"));
        assert!(overview_plain.contains("Top Models"));

        let context_plain: String = view.tabs[3]
            .lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(context_plain.contains("Context Window"));
        assert!(context_plain.contains("[Healthy]"));
        assert!(context_plain.contains("Context Breakdown"));
    }

    #[test]
    fn build_stats_view_adapts_to_narrow_ascii_viewport() {
        let report = sample_report();
        let narrow = RenderContext {
            width: 60,
            height: 20,
            glyphs: RenderGlyphs {
                ascii: true,
                nerd: false,
            },
            theme: RenderTheme::default(),
        };
        let view = build_stats_view(StatsRange::Day, &report, None, &narrow);
        assert_eq!(view.active_filter.as_deref(), Some("24h"));
        let models_plain: String = view.tabs[1]
            .lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!models_plain.contains("TPS"));
        assert!(!models_plain.contains('█'));
    }

    fn tab_plain(view: &StatsView, tab_idx: usize) -> String {
        view.tabs[tab_idx]
            .lines
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>()
            .join("\n")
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

    #[test]
    fn overview_swaps_fourth_kpi_to_output_tps_when_unpriced() {
        let mut report = sample_report();
        report.usage.cost_micros = None;
        let view = build_stats_view(StatsRange::Month, &report, None, &RenderContext::default());
        let overview = tab_plain(&view, 0);
        assert!(overview.contains("Output TPS"));
        assert!(overview.contains("45.2 tok/s"));
        assert!(!overview.contains("Est. Cost"));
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
        let view = build_stats_view(StatsRange::Day, &report, None, &RenderContext::default());
        let overview = tab_plain(&view, 0);
        assert!(overview.contains("No usage events recorded"));
        assert!(overview.contains("Activity (last 24 weeks)"));
        assert!(overview.contains("1 active days"));
    }

    #[test]
    fn build_stats_view_handles_empty_report_and_missing_context() {
        let view = build_stats_view(
            StatsRange::Week,
            &StatsReport::default(),
            None,
            &RenderContext::default(),
        );
        assert_eq!(view.active_filter.as_deref(), Some("7d"));
        assert!(tab_plain(&view, 0).contains("No usage events recorded"));
        assert!(tab_plain(&view, 1).contains("No model usage recorded"));
        assert!(tab_plain(&view, 2).contains("No tool calls recorded"));
        assert!(tab_plain(&view, 3).contains("No active session context snapshot"));
    }

    #[test]
    fn context_meter_status_transitions_across_thresholds() {
        let cases = [
            ("59_pct", 59_000, "[Healthy]"),
            ("60_pct", 60_000, "[Caution]"),
            ("80_pct", 80_000, "[Caution]"),
            ("81_pct", 81_000, "[Near limit]"),
        ];
        for (name, used, expected_badge) in cases {
            let view = build_stats_view(
                StatsRange::All,
                &StatsReport::default(),
                Some(&sample_session_context(used, 100_000)),
                &RenderContext::default(),
            );
            let context = tab_plain(&view, 3);
            assert!(
                context.contains(expected_badge),
                "case `{name}` expected `{expected_badge}` in:\n{context}"
            );
        }
    }

    #[test]
    fn context_window_unknown_stays_healthy_without_false_near_limit_warning() {
        let mut ctx = sample_session_context(42_000, 200_000);
        ctx.context_window = None;
        ctx.provider = None;

        let view = build_stats_view(
            StatsRange::Month,
            &StatsReport::default(),
            Some(&ctx),
            &RenderContext::default(),
        );
        let context = tab_plain(&view, 3);
        assert!(context.contains("[Healthy]"));
        assert!(context.contains("42.0K used (window unknown)"));
        assert!(context.contains("Window size unknown"));
        assert!(!context.contains("Free space"));
        assert!(context.contains("Context usage is healthy"));
    }

    #[test]
    fn meter_threshold_pins_pointer_and_flips_label_at_right_edge() {
        let ctx = DrawCtx {
            theme: RenderTheme::default(),
            glyphs: &UNICODE_GLYPHS,
            breakpoint: Breakpoint::Wide,
        };
        let cases = [
            ("10_pct_wide", 10.0, 102, true),
            ("40_pct_wide", 40.0, 102, true),
            ("80_pct_wide", 80.0, 102, true),
            ("90_pct_wide", 90.0, 102, false),
            ("95_pct_wide", 95.0, 102, false),
            ("100_pct_wide", 100.0, 102, false),
            ("80_pct_narrow", 80.0, 30, false),
            ("50_pct_tiny", 50.0, 10, false),
        ];

        for (name, pct, width, expect_right_label) in cases {
            let line = render_meter_threshold(pct, width, ctx);
            let plain = strip_ansi(&render_ansi_line(&line));
            assert!(
                plain.width() <= width,
                "case `{name}` overflowed width {width}: `{plain}`"
            );
            let expected_col = rounded_share_cells(pct / 100.0, width - 1);
            let pointer_byte = plain
                .find('▾')
                .unwrap_or_else(|| panic!("case `{name}` missing pointer in `{plain}`"));
            let actual_col = plain[..pointer_byte].width();
            assert_eq!(actual_col, expected_col, "case `{name}` pointer column");
            if expect_right_label {
                assert!(
                    plain.contains(&format!("▾ auto-compact {pct:.0}%")),
                    "case `{name}` expected right label in `{plain}`"
                );
            } else if width >= 20 {
                assert!(
                    plain.contains(&format!("auto-compact {pct:.0}% ▾")),
                    "case `{name}` expected flipped left label in `{plain}`"
                );
            }
        }
    }

    #[test]
    fn build_stats_view_handles_tiny_width_without_panicking() {
        let report = sample_report();
        let snapshot = sample_session_context(42_000, 200_000);
        let tiny = RenderContext {
            width: 1,
            height: 1,
            glyphs: RenderGlyphs::default(),
            theme: RenderTheme::default(),
        };
        let view = build_stats_view(StatsRange::Month, &report, Some(&snapshot), &tiny);
        assert_eq!(view.tabs.len(), 4);
    }
}
