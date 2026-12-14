//! Autonomous 4-tab ANSI fullscreen view renderer for `/stats`.

pub use ox_protocol::plugin::SessionContextSnapshot;
use ox_protocol::tui::{GlyphsInput, PluginThemeInput, ThemeStyle};
pub use ox_protocol::tui::{ViewFilter, ViewTab};
use ox_tui_ansi::{parse_color, render_widget_to_ansi};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, Wrap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use crate::db::{
    DailyActivity, StatsRange, StatsReport, ToolUsageSummary, UsageSummary, parse_ymd, u64_to_f64,
};
use crate::report::{format_bytes, format_cost_usd, format_duration_ms, format_pct, format_tokens};

const DEFAULT_VIEW_WIDTH: u16 = 102;
const TOP_MODELS_LIMIT: usize = 5;
const WIDE_MIN_WIDTH: u16 = 98;
const MEDIUM_MIN_WIDTH: u16 = 78;
const PAIR_GAP_WIDTH: u16 = 3;
const TABLE_COL_GAP: u16 = 2;
const TABLE_MIN_COL_WIDTH: u16 = 4;
const HEATMAP_GUTTER_WIDTH: usize = 4;

/// Semantic theme palette parsed from `context.render.theme` with Catppuccin Mocha defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsTheme {
    /// Primary body foreground.
    pub fg: Style,
    /// Muted / secondary metadata.
    pub muted: Style,
    /// Neutral border / divider.
    pub border: Style,
    /// Focused border / heatmap level 1.
    pub border_focused: Style,
    /// Title / prominent KPI values.
    pub title: Style,
    /// Section headings.
    pub heading: Style,
    /// Accent / bar chart fill.
    pub accent: Style,
    /// Link / heatmap level 2.
    pub link: Style,
    /// Table horizontal rule.
    pub table_border: Style,
    /// Healthy / success tone.
    pub ok: Style,
    /// Caution / warning tone.
    pub warn: Style,
    /// Error / critical tone.
    pub error: Style,
    /// Informational notice tone.
    pub info: Style,
}

impl Default for StatsTheme {
    fn default() -> Self {
        let rgb = |r, g, b| Style::new().fg(Color::Rgb(r, g, b));
        Self {
            fg: rgb(0xcd, 0xd6, 0xf4),
            muted: rgb(0x6c, 0x70, 0x86),
            border: rgb(0x45, 0x47, 0x5a),
            border_focused: rgb(0xb4, 0xbe, 0xfe),
            title: rgb(0x89, 0xb4, 0xfa).add_modifier(Modifier::BOLD),
            heading: rgb(0x89, 0xb4, 0xfa).add_modifier(Modifier::BOLD),
            accent: rgb(0xf9, 0xe2, 0xaf),
            link: rgb(0x89, 0xb4, 0xfa),
            table_border: rgb(0x6c, 0x70, 0x86),
            ok: rgb(0x89, 0xb4, 0xfa),
            warn: rgb(0xf9, 0xe2, 0xaf),
            error: rgb(0xf3, 0x8b, 0xa8),
            info: rgb(0xcb, 0xa6, 0xf7),
        }
    }
}

macro_rules! resolve_theme_fields {
    ($src:expr, $defaults:expr, $($field:ident),+ $(,)?) => {
        StatsTheme {
            $($field: resolve_theme_style(&$src.$field, $defaults.$field),)+
        }
    };
}

impl StatsTheme {
    /// Resolves a [`StatsTheme`] from a host [`PluginThemeInput`], falling back to defaults for
    /// unset slots.
    #[must_use]
    pub fn from_input(input: &PluginThemeInput) -> Self {
        let d = Self::default();
        resolve_theme_fields!(
            input,
            d,
            fg,
            muted,
            border,
            border_focused,
            title,
            heading,
            accent,
            link,
            table_border,
            ok,
            warn,
            error,
            info,
        )
    }
}

/// Parsed host render context forwarded via `PluginCommandContext::render`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderContext {
    /// Available body width in display columns.
    pub width: u16,
    /// Glyph capabilities.
    pub glyphs: GlyphsInput,
    /// Resolved semantic theme palette.
    pub theme: StatsTheme,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self {
            width: DEFAULT_VIEW_WIDTH,
            glyphs: GlyphsInput::default(),
            theme: StatsTheme::default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireTheme {
    fg: ThemeStyle,
    muted: ThemeStyle,
    border: ThemeStyle,
    border_focused: ThemeStyle,
    title: ThemeStyle,
    heading: ThemeStyle,
    accent: ThemeStyle,
    link: ThemeStyle,
    table_border: ThemeStyle,
    ok: ThemeStyle,
    warn: ThemeStyle,
    error: ThemeStyle,
    info: ThemeStyle,
}

#[derive(Debug, Default, Deserialize)]
struct WireRenderContext {
    width: Option<u16>,
    glyphs: Option<GlyphsInput>,
    theme: Option<WireTheme>,
}

impl RenderContext {
    /// Parses a [`RenderContext`] from an optional `context.render` JSON value, falling back to
    /// defaults for missing or malformed fields.
    #[must_use]
    pub fn from_value(raw: Option<&Value>) -> Self {
        let defaults = Self::default();
        let Some(val) = raw else {
            return defaults;
        };
        let Ok(wire) = serde_json::from_value::<WireRenderContext>(val.clone()) else {
            return defaults;
        };
        let theme = wire.theme.map_or(defaults.theme, |wt| {
            let d = defaults.theme;
            resolve_theme_fields!(
                wt,
                d,
                fg,
                muted,
                border,
                border_focused,
                title,
                heading,
                accent,
                link,
                table_border,
                ok,
                warn,
                error,
                info,
            )
        });
        Self {
            width: wire.width.unwrap_or(defaults.width).max(1),
            glyphs: wire.glyphs.unwrap_or(defaults.glyphs),
            theme,
        }
    }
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

/// Builds the 4-tab ANSI [`StatsView`] (`Overview`, `Models`, `Tools`, `Context`) for `render_ctx`.
pub fn build_stats_view(
    range: StatsRange,
    report: &StatsReport,
    session_context: Option<&SessionContextSnapshot>,
    render_ctx: &RenderContext,
) -> StatsView {
    let ctx = DrawCtx {
        theme: render_ctx.theme,
        glyphs: ViewGlyphs::from_glyphs(&render_ctx.glyphs),
        breakpoint: Breakpoint::from_width(render_ctx.width),
    };
    let width = render_ctx.width;
    let filters = [("24h", "24h"), ("7d", "7d"), ("30d", "30d"), ("all", "All")]
        .into_iter()
        .map(|(id, label)| ViewFilter {
            id: id.to_owned(),
            label: label.to_owned(),
            args: id.to_owned(),
        })
        .collect();

    StatsView {
        title: "Stats".to_owned(),
        filters,
        active_filter: Some(range.filter_id().to_owned()),
        tabs: vec![
            build_overview_tab(range, report, width, ctx),
            build_models_tab(range, &report.usage, width, ctx),
            build_tools_tab(range, &report.tools, width, ctx),
            build_context_tab(session_context, width, ctx),
        ],
    }
}

fn resolve_theme_style(wire: &ThemeStyle, fallback: Style) -> Style {
    let fg = wire.fg.as_deref().and_then(parse_color);
    let bg = wire.bg.as_deref().and_then(parse_color);
    let has_any = fg.is_some()
        || bg.is_some()
        || wire.bold.is_some()
        || wire.dim.is_some()
        || wire.italic.is_some()
        || wire.underlined.is_some();
    if !has_any {
        return fallback;
    }
    let mut style = Style::new();
    if let Some(c) = fg {
        style = style.fg(c);
    }
    if let Some(c) = bg {
        style = style.bg(c);
    }
    for (flag, modifier) in [
        (wire.bold, Modifier::BOLD),
        (wire.dim, Modifier::DIM),
        (wire.italic, Modifier::ITALIC),
        (wire.underlined, Modifier::UNDERLINED),
    ] {
        if flag == Some(true) {
            style = style.add_modifier(modifier);
        }
    }
    style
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

const UNICODE_GLYPHS: ViewGlyphs = ViewGlyphs {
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

const NERD_GLYPHS: ViewGlyphs = ViewGlyphs {
    notice_info: "\u{f05a}",
    notice_tip: "\u{f0eb}",
    notice_warning: "\u{f071}",
    ..UNICODE_GLYPHS
};

const ASCII_GLYPHS: ViewGlyphs = ViewGlyphs {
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

impl ViewGlyphs {
    const fn from_glyphs(glyphs: &GlyphsInput) -> &'static Self {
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
    theme: StatsTheme,
    glyphs: &'static ViewGlyphs,
    breakpoint: Breakpoint,
}

fn build_overview_tab(
    range: StatsRange,
    report: &StatsReport,
    width: u16,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines = Vec::new();
    let usage = &report.usage;

    if usage.turns == 0 {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!(
                "No usage events recorded for {}. Start a conversation or switch the timeframe filter above.",
                range.label()
            ),
            width,
            ctx,
        ));
        if report.heatmap.iter().any(|day| day.value > 0) {
            lines.push(String::new());
            lines.extend(render_heatmap(&report.heatmap, width, ctx));
        }
    } else {
        lines.extend(render_kpi_strip(&build_kpi_items(usage), width, ctx));
        lines.push(String::new());
        let highlights = build_highlights_spec(report);
        if report.heatmap.is_empty() {
            lines.extend(render_table_lines(&highlights, width, ctx));
        } else if ctx.breakpoint == Breakpoint::Wide {
            lines.extend(render_heatmap_and_table(
                &report.heatmap,
                &highlights,
                width,
                ctx,
            ));
        } else {
            lines.extend(render_heatmap(&report.heatmap, width, ctx));
            lines.push(String::new());
            lines.extend(render_table_lines(&highlights, width, ctx));
        }

        if !usage.by_model.is_empty() {
            lines.push(String::new());
            let items: Vec<BarItem> = usage
                .by_model
                .iter()
                .take(TOP_MODELS_LIMIT)
                .map(|m| {
                    (
                        m.model.clone(),
                        format_tokens(m.total_tokens()),
                        (m.share_pct / 100.0).clamp(0.0, 1.0),
                        Some(format!("{} · {} turns", format_pct(m.share_pct), m.turns)),
                    )
                })
                .collect();
            lines.extend(render_bar_list("Top Models", &items, width, ctx));
        }
    }

    ViewTab {
        id: Some("overview".to_owned()),
        label: "Overview".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        lines,
    }
}

fn build_models_tab(range: StatsRange, usage: &UsageSummary, width: u16, ctx: DrawCtx) -> ViewTab {
    let mut lines = Vec::new();
    if usage.by_model.is_empty() {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!("No model usage recorded for {}.", range.label()),
            width,
            ctx,
        ));
    } else {
        let items: Vec<BarItem> = usage
            .by_model
            .iter()
            .map(|m| {
                (
                    m.model.clone(),
                    format_tokens(m.total_tokens()),
                    (m.share_pct / 100.0).clamp(0.0, 1.0),
                    Some(format_pct(m.share_pct)),
                )
            })
            .collect();
        lines.extend(render_bar_list("Token Share by Model", &items, width, ctx));
        lines.push(String::new());
        lines.extend(render_table_lines(
            &build_models_table_spec(usage),
            width,
            ctx,
        ));
    }

    ViewTab {
        id: Some("models".to_owned()),
        label: "Models".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        lines,
    }
}

fn build_tools_tab(
    range: StatsRange,
    tools: &[ToolUsageSummary],
    width: u16,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines = Vec::new();
    if tools.is_empty() {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!("No tool calls recorded for {}.", range.label()),
            width,
            ctx,
        ));
    } else {
        let items: Vec<BarItem> = tools
            .iter()
            .map(|t| {
                (
                    t.tool_name.clone(),
                    format_calls(t.calls),
                    (t.share_pct / 100.0).clamp(0.0, 1.0),
                    Some(format_pct(t.share_pct)),
                )
            })
            .collect();
        lines.extend(render_bar_list("Tool Call Share", &items, width, ctx));
        lines.push(String::new());

        let total_calls: u64 = tools.iter().map(|t| t.calls).sum();
        let total_errors: u64 = tools.iter().map(|t| t.error_count).sum();
        let table = TableSpec {
            title: Some("Tool Breakdown"),
            show_header: true,
            columns: &[
                ("Tool", Alignment::Left, 0),
                ("Calls", Alignment::Right, 0),
                ("Share", Alignment::Right, 1),
                ("Err %", Alignment::Right, 1),
                ("Avg Time", Alignment::Right, 2),
                ("Avg Out", Alignment::Right, 3),
            ],
            rows: tools
                .iter()
                .map(|t| {
                    vec![
                        t.tool_name.clone(),
                        t.calls.to_string(),
                        format_pct(t.share_pct),
                        format_pct(t.error_pct),
                        t.avg_duration_ms
                            .map_or_else(|| "--".to_owned(), format_duration_ms),
                        t.avg_output_bytes
                            .map_or_else(|| "--".to_owned(), format_bytes),
                    ]
                })
                .collect(),
            row_swatches: Vec::new(),
            footer: Some(vec![
                "Total".to_owned(),
                total_calls.to_string(),
                format_pct(100.0),
                format_pct(ratio_pct(total_errors, total_calls)),
                weighted_mean(tools, |t| (t.calls, t.avg_duration_ms))
                    .map_or_else(|| "--".to_owned(), format_duration_ms),
                weighted_mean(tools, |t| (t.calls, t.avg_output_bytes))
                    .map_or_else(|| "--".to_owned(), format_bytes),
            ]),
        };
        lines.extend(render_table_lines(&table, width, ctx));
    }

    ViewTab {
        id: Some("tools".to_owned()),
        label: "Tools".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        lines,
    }
}

fn build_context_tab(
    session_context: Option<&SessionContextSnapshot>,
    width: u16,
    ctx: DrawCtx,
) -> ViewTab {
    let lines = match session_context {
        None => render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            "No active session context snapshot is available. Run /stats inside an interactive session to inspect live context window usage.",
            width,
            ctx,
        ),
        Some(snapshot) => build_context_lines(snapshot, width, ctx),
    };

    ViewTab {
        id: Some("context".to_owned()),
        label: "Context".to_owned(),
        scope_label: Some("Current session".to_owned()),
        filterable: false,
        lines,
    }
}

type KpiItem = (&'static str, String, Option<String>);
type BarItem = (String, String, f64, Option<String>);
type TableCol = (&'static str, Alignment, u8);

struct TableSpec {
    title: Option<&'static str>,
    show_header: bool,
    columns: &'static [TableCol],
    rows: Vec<Vec<String>>,
    row_swatches: Vec<Option<(&'static str, Style)>>,
    footer: Option<Vec<String>>,
}

fn build_kpi_items(usage: &UsageSummary) -> Vec<KpiItem> {
    let turns = if usage.error_turns > 0 {
        format!("{} turns · {} err", usage.turns, usage.error_turns)
    } else {
        format!("{} turns", usage.turns)
    };
    let tokens = format!(
        "{} in · {} out",
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens)
    );
    let latency = match (usage.avg_duration_ms, usage.avg_ttft_ms) {
        (Some(d), Some(t)) => Some(format!(
            "avg {} · TTFT {}",
            format_duration_ms(d),
            format_duration_ms(t)
        )),
        (Some(d), None) => Some(format!("avg {}", format_duration_ms(d))),
        (None, Some(t)) => Some(format!("TTFT {}", format_duration_ms(t))),
        (None, None) => None,
    };
    let fourth = if let Some(cost_micros) = usage.cost_micros {
        let detail = match (usage.output_tps, latency) {
            (Some(tps), Some(lat)) => Some(format!("{tps:.1} tok/s · {lat}")),
            (Some(tps), None) => Some(format!("{tps:.1} tok/s")),
            (None, lat) => lat,
        };
        ("Est. Cost", format_cost_usd(cost_micros), detail)
    } else {
        (
            "Output TPS",
            usage
                .output_tps
                .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1} tok/s")),
            latency,
        )
    };

    vec![
        ("Sessions", usage.sessions.to_string(), Some(turns)),
        (
            "Total Tokens",
            format_tokens(usage.total_tokens()),
            Some(tokens),
        ),
        (
            "Cache Hit Rate",
            usage
                .cache_hit_pct
                .map_or_else(|| "--".to_owned(), format_pct),
            Some(format!("{} read", format_tokens(usage.cache_read_tokens))),
        ),
        fourth,
    ]
}

fn render_kpi_strip(items: &[KpiItem], width: u16, ctx: DrawCtx) -> Vec<String> {
    if items.is_empty() || width == 0 {
        return Vec::new();
    }
    let cols = items
        .len()
        .min(match ctx.breakpoint {
            Breakpoint::Wide | Breakpoint::Medium => 4,
            Breakpoint::Narrow => 2,
        })
        .max(1);
    let sep = if ctx.breakpoint == Breakpoint::Wide {
        format!(" {} ", ctx.glyphs.rule_v)
    } else {
        format!("{} ", ctx.glyphs.rule_v)
    };
    let sep_w = u16::try_from(sep.width()).unwrap_or(2);
    let total_h: u16 = items
        .chunks(cols)
        .enumerate()
        .map(|(i, c)| {
            u16::from(i > 0)
                + if c.iter().any(|k| k.2.is_some()) {
                    3
                } else {
                    2
                }
        })
        .sum();

    render_widget_to_ansi(width, total_h, |frame| {
        let mut row_y = 0u16;
        for (row_idx, chunk) in items.chunks(cols).enumerate() {
            if row_idx > 0 {
                row_y = row_y.saturating_add(1);
            }
            let show_detail = chunk.iter().any(|k| k.2.is_some());
            let row_h = if show_detail { 3 } else { 2 };
            let mut constraints = Vec::with_capacity(chunk.len() * 2);
            for i in 0..chunk.len() {
                if i > 0 {
                    constraints.push(Constraint::Length(sep_w));
                }
                constraints.push(Constraint::Fill(1));
            }
            let rects = Layout::horizontal(&constraints).split(Rect::new(0, row_y, width, row_h));
            for (i, (label, value, detail)) in chunk.iter().enumerate() {
                if i > 0 {
                    let sep_lines: Vec<Line<'static>> = (0..row_h)
                        .map(|_| Line::styled(sep.clone(), ctx.theme.border))
                        .collect();
                    frame.render_widget(Paragraph::new(sep_lines), rects[i * 2 - 1]);
                }
                let mut cell_lines = vec![
                    Line::styled(*label, ctx.theme.muted),
                    Line::styled(value.as_str(), ctx.theme.fg.add_modifier(Modifier::BOLD)),
                ];
                if show_detail {
                    cell_lines.push(Line::styled(
                        detail.as_deref().unwrap_or(""),
                        ctx.theme.muted,
                    ));
                }
                frame.render_widget(Paragraph::new(cell_lines), rects[i * 2]);
            }
            row_y = row_y.saturating_add(row_h);
        }
    })
}

fn render_heatmap(days: &[DailyActivity], width: u16, ctx: DrawCtx) -> Vec<String> {
    let lines = heatmap_lines(days, width, ctx);
    let height = u16::try_from(lines.len()).unwrap_or(0);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        frame.render_widget(Paragraph::new(lines), frame.area());
    })
}

fn render_heatmap_and_table(
    days: &[DailyActivity],
    table: &TableSpec,
    width: u16,
    ctx: DrawCtx,
) -> Vec<String> {
    let left_w = u16::try_from(u32::from(width.saturating_sub(PAIR_GAP_WIDTH)) * 52 / 100)
        .unwrap_or(width)
        .max(28);
    let left_lines = heatmap_lines(days, left_w, ctx);
    let left_h = u16::try_from(left_lines.len()).unwrap_or(0);
    let height = left_h.max(table_height(table));
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        let cols = Layout::horizontal([
            Constraint::Length(left_w),
            Constraint::Length(PAIR_GAP_WIDTH),
            Constraint::Min(0),
        ])
        .split(frame.area());
        frame.render_widget(Paragraph::new(left_lines), cols[0]);
        let rule_lines: Vec<Line<'static>> = (0..height)
            .map(|_| Line::styled(format!(" {} ", ctx.glyphs.rule_v), ctx.theme.border))
            .collect();
        frame.render_widget(Paragraph::new(rule_lines), cols[1]);
        render_table_widget(frame, cols[2], table, ctx);
    })
}

struct HeatmapWeek<'a> {
    month: Option<u32>,
    slots: [Option<&'a DailyActivity>; 7],
}

fn heatmap_lines(days: &[DailyActivity], width: u16, ctx: DrawCtx) -> Vec<Line<'static>> {
    let active_days = days.iter().filter(|d| d.value > 0).count();
    let subtitle = format!("{active_days} active days");
    let width_usize = usize::from(width);
    let mut lines = vec![section_heading_line(
        "Activity (last 24 weeks)",
        Some(&subtitle),
        ctx,
    )];
    if days.is_empty() {
        lines.push(Line::styled("No activity data.", ctx.theme.muted));
        return lines;
    }

    let weeks = build_heatmap_weeks(days);
    let max_weeks = width_usize.saturating_sub(HEATMAP_GUTTER_WIDTH) / 2;
    let visible = if max_weeks == 0 {
        &weeks[weeks.len().saturating_sub(1)..]
    } else if weeks.len() > max_weeks {
        &weeks[weeks.len() - max_weeks..]
    } else {
        &weeks[..]
    };

    if let Some(month_line) = build_month_header(visible, width_usize, ctx) {
        lines.push(month_line);
    }

    let day_labels = ["Mon ", "    ", "Wed ", "    ", "Fri ", "    ", "    "];
    for (dow, label) in day_labels.iter().enumerate() {
        let mut spans = vec![Span::styled(*label, ctx.theme.muted)];
        for (week_idx, week) in visible.iter().enumerate() {
            if week_idx > 0 {
                spans.push(Span::raw(" "));
            }
            if let Some(day) = week.slots[dow] {
                let level = usize::from(day.level.min(4));
                spans.push(Span::styled(
                    ctx.glyphs.heatmap_levels[level],
                    heatmap_level_style(level, ctx.theme),
                ));
            } else {
                spans.push(Span::raw(" "));
            }
        }
        lines.push(Line::from(spans));
    }

    let mut legend = vec![Span::styled("Less ", ctx.theme.muted)];
    for (level, glyph) in ctx.glyphs.heatmap_levels.iter().enumerate() {
        if level > 0 {
            legend.push(Span::raw(" "));
        }
        legend.push(Span::styled(*glyph, heatmap_level_style(level, ctx.theme)));
    }
    legend.push(Span::styled(" More", ctx.theme.muted));
    let used: usize = legend.iter().map(Span::width).sum();
    if used + " (tokens)".width() <= width_usize {
        legend.push(Span::styled(" (tokens)", ctx.theme.muted));
    }
    lines.push(Line::from(legend));
    lines
}

fn build_heatmap_weeks(days: &[DailyActivity]) -> Vec<HeatmapWeek<'_>> {
    let mut weeks: Vec<HeatmapWeek<'_>> = Vec::new();
    let mut current_week: Option<i64> = None;

    for (idx, day) in days.iter().enumerate() {
        let (week_key, dow, month) = if let Some((ordinal, month)) = parse_ymd(&day.date) {
            let dow = usize::try_from((ordinal + 3).rem_euclid(7)).unwrap_or(0);
            let week_key = (ordinal - i64::try_from(dow).unwrap_or(0)).div_euclid(7);
            (week_key, dow, Some(month))
        } else {
            (i64::try_from(idx / 7).unwrap_or(0), idx % 7, None)
        };

        if current_week != Some(week_key) {
            weeks.push(HeatmapWeek {
                month,
                slots: [None; 7],
            });
            current_week = Some(week_key);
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

fn build_month_header(
    weeks: &[HeatmapWeek<'_>],
    width: usize,
    ctx: DrawCtx,
) -> Option<Line<'static>> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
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
            header.push_str(&" ".repeat(target_col - header.len()));
            header.push_str(label);
            prev_month = Some(month);
        }
    }
    (!header.trim().is_empty()).then(|| Line::styled(header, ctx.theme.muted))
}

fn heatmap_level_style(level: usize, theme: StatsTheme) -> Style {
    match level {
        0 => theme.muted,
        1 => fg_only(theme.border_focused),
        2 => fg_only(theme.link),
        3 => fg_only(theme.ok),
        _ => fg_only(theme.ok).add_modifier(Modifier::BOLD),
    }
}

fn render_bar_list(title: &str, items: &[BarItem], width: u16, ctx: DrawCtx) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let height = u16::try_from(items.len().max(1) + 1).unwrap_or(u16::MAX);
    render_widget_to_ansi(width, height, |frame| {
        frame.render_widget(
            Paragraph::new(section_heading_line(title, None, ctx)),
            Rect::new(0, 0, width, 1),
        );
        if items.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::styled("No items.", ctx.theme.muted)),
                Rect::new(0, 1, width, 1),
            );
            return;
        }

        let (constraints, show_detail) = bar_list_constraints(items, width);

        for (idx, (label, value, share, detail)) in items.iter().enumerate() {
            let y = 1 + u16::try_from(idx).unwrap_or(0);
            let cols = Layout::horizontal(&constraints).split(Rect::new(0, y, width, 1));
            frame.render_widget(
                Paragraph::new(Line::styled(label.as_str(), ctx.theme.fg)),
                cols[0],
            );
            let bar_w = usize::from(cols[2].width);
            if bar_w > 0 {
                let clamped = if share.is_finite() {
                    share.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut filled = rounded_share_cells(clamped, bar_w);
                if clamped > 0.0 && filled == 0 {
                    filled = 1;
                }
                let bar = Line::from(vec![
                    Span::styled(
                        ctx.glyphs.bar_filled.repeat(filled),
                        fg_only(ctx.theme.accent),
                    ),
                    Span::styled(
                        ctx.glyphs.bar_empty.repeat(bar_w.saturating_sub(filled)),
                        ctx.theme.muted,
                    ),
                ]);
                frame.render_widget(Paragraph::new(bar), cols[2]);
            }
            frame.render_widget(
                Paragraph::new(Line::styled(value.as_str(), ctx.theme.fg))
                    .alignment(Alignment::Right),
                cols[4],
            );
            if show_detail {
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        detail.as_deref().unwrap_or(""),
                        ctx.theme.muted,
                    ))
                    .alignment(Alignment::Right),
                    cols[6],
                );
            }
        }
    })
}

fn bar_list_constraints(items: &[BarItem], width: u16) -> (Vec<Constraint>, bool) {
    let w = usize::from(width);
    let gap = if w >= 24 { 2 } else { 1 };
    let val_w = items
        .iter()
        .map(|i| i.1.width())
        .max()
        .unwrap_or(0)
        .min(w / 3);
    let detail_w = if w >= 48 && items.iter().any(|i| i.3.is_some()) {
        items
            .iter()
            .filter_map(|i| i.3.as_deref())
            .map(unicode_width::UnicodeWidthStr::width)
            .max()
            .unwrap_or(0)
            .min(w / 4)
    } else {
        0
    };
    let fixed = val_w + 2 * gap + if detail_w > 0 { gap + detail_w } else { 0 };
    let label_cap = if w >= 24 {
        (w * 38 / 100).clamp(8, 28)
    } else {
        w.saturating_sub(fixed + 2)
    };
    let label_w = items
        .iter()
        .map(|i| i.0.width())
        .max()
        .unwrap_or(0)
        .min(label_cap)
        .min(w.saturating_sub(fixed + 4.min(w / 4)));

    let to_u16 = |n: usize| u16::try_from(n).unwrap_or(0);
    let mut constraints = vec![
        Constraint::Length(to_u16(label_w)),
        Constraint::Length(to_u16(gap)),
        Constraint::Min(0),
        Constraint::Length(to_u16(gap)),
        Constraint::Length(to_u16(val_w)),
    ];
    if detail_w > 0 {
        constraints.push(Constraint::Length(to_u16(gap)));
        constraints.push(Constraint::Length(to_u16(detail_w)));
    }
    (constraints, detail_w > 0)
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
        title: Some("Highlights"),
        show_header: false,
        columns: &[
            ("Metric", Alignment::Left, 0),
            ("Value", Alignment::Right, 0),
        ],
        rows,
        row_swatches: Vec::new(),
        footer: None,
    }
}

fn build_models_table_spec(usage: &UsageSummary) -> TableSpec {
    let fmt_opt_tps = |tps: Option<f64>| tps.map_or_else(|| "--".to_owned(), |v| format!("{v:.1}"));
    let fmt_opt_pct = |pct: Option<f64>| pct.map_or_else(|| "--".to_owned(), format_pct);
    let fmt_opt_cost = |c: Option<i64>| c.map_or_else(|| "--".to_owned(), format_cost_usd);
    TableSpec {
        title: Some("Model Breakdown"),
        show_header: true,
        columns: &[
            ("Model", Alignment::Left, 0),
            ("Turns", Alignment::Right, 1),
            ("In", Alignment::Right, 0),
            ("Out", Alignment::Right, 0),
            ("Cache %", Alignment::Right, 2),
            ("TPS", Alignment::Right, 3),
            ("Est. Cost", Alignment::Right, 2),
        ],
        rows: usage
            .by_model
            .iter()
            .map(|m| {
                vec![
                    m.model.clone(),
                    m.turns.to_string(),
                    format_tokens(m.input_tokens),
                    format_tokens(m.output_tokens),
                    fmt_opt_pct(m.cache_hit_pct),
                    fmt_opt_tps(m.output_tps),
                    fmt_opt_cost(m.cost_micros),
                ]
            })
            .collect(),
        row_swatches: Vec::new(),
        footer: Some(vec![
            "Total".to_owned(),
            usage.turns.to_string(),
            format_tokens(usage.input_tokens),
            format_tokens(usage.output_tokens),
            fmt_opt_pct(usage.cache_hit_pct),
            fmt_opt_tps(usage.output_tps),
            fmt_opt_cost(usage.cost_micros),
        ]),
    }
}

fn table_height(spec: &TableSpec) -> u16 {
    let title_h = u16::from(spec.title.is_some());
    if spec.columns.is_empty() {
        return title_h;
    }
    title_h
        .saturating_add(u16::from(spec.show_header))
        .saturating_add(1)
        .saturating_add(u16::try_from(spec.rows.len().max(1)).unwrap_or(1))
        .saturating_add(if spec.footer.is_some() { 2 } else { 0 })
}

fn render_table_lines(spec: &TableSpec, width: u16, ctx: DrawCtx) -> Vec<String> {
    let height = table_height(spec);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        render_table_widget(frame, frame.area(), spec, ctx);
    })
}

fn render_table_widget(frame: &mut Frame<'_>, area: Rect, spec: &TableSpec, ctx: DrawCtx) {
    let mut y = area.y;
    if let Some(title) = spec.title {
        frame.render_widget(
            Paragraph::new(section_heading_line(title, None, ctx)),
            Rect::new(area.x, y, area.width, 1),
        );
        y = y.saturating_add(1);
    }
    if spec.columns.is_empty() || y >= area.bottom() {
        return;
    }

    let max_priority = match ctx.breakpoint {
        Breakpoint::Wide => u8::MAX,
        Breakpoint::Medium => 2,
        Breakpoint::Narrow => 1,
    };
    let visible: Vec<usize> = spec
        .columns
        .iter()
        .enumerate()
        .filter(|(_, col)| col.2 <= max_priority)
        .map(|(idx, _)| idx)
        .collect();
    let swatch_pad = if spec.row_swatches.is_empty() { 0 } else { 2 };
    let col_widths = compute_table_widths(&visible, spec, swatch_pad, area.width);
    let gap_total = TABLE_COL_GAP
        .saturating_mul(u16::try_from(col_widths.len().saturating_sub(1)).unwrap_or(0));
    let rule_w = col_widths
        .iter()
        .copied()
        .fold(0u16, u16::saturating_add)
        .saturating_add(gap_total)
        .min(area.width);
    let rule: String = std::iter::repeat_n(ctx.glyphs.rule_h, usize::from(rule_w)).collect();

    let constraints: Vec<Constraint> = col_widths.iter().map(|&w| Constraint::Length(w)).collect();
    let body_count = spec.rows.len();
    let mut rows: Vec<Row<'_>> = if spec.rows.is_empty() {
        vec![Row::new(vec![Cell::from(Line::styled(
            "No rows.",
            ctx.theme.muted,
        ))])]
    } else {
        spec.rows
            .iter()
            .enumerate()
            .map(|(i, vals)| {
                let swatch = spec.row_swatches.get(i).copied().flatten();
                let mut row = build_table_row(&visible, spec.columns, vals, swatch, ctx.theme.fg);
                if spec.footer.is_some() && i + 1 == body_count {
                    row = row.bottom_margin(1);
                }
                row
            })
            .collect()
    };
    if let Some(footer_vals) = spec.footer.as_deref() {
        rows.push(build_table_row(
            &visible,
            spec.columns,
            footer_vals,
            None,
            ctx.theme.fg.add_modifier(Modifier::BOLD),
        ));
    }

    let mut table = Table::new(rows, &constraints).column_spacing(TABLE_COL_GAP);
    let top_rule_y = if spec.show_header {
        let header = visible
            .iter()
            .map(|&idx| {
                let (label, align, _) = spec.columns[idx];
                Cell::from(Line::styled(label, ctx.theme.muted).alignment(align))
            })
            .collect::<Vec<_>>();
        table = table.header(Row::new(header).bottom_margin(1));
        frame.render_widget(table, Rect::new(area.x, y, area.width, area.bottom() - y));
        y.saturating_add(1)
    } else {
        let table_y = y.saturating_add(1);
        if table_y < area.bottom() {
            frame.render_widget(
                table,
                Rect::new(area.x, table_y, area.width, area.bottom() - table_y),
            );
        }
        y
    };

    draw_table_rules(
        frame,
        area,
        top_rule_y,
        body_count,
        spec.footer.is_some(),
        &rule,
        ctx,
    );
}

fn draw_table_rules(
    frame: &mut Frame<'_>,
    area: Rect,
    top_rule_y: u16,
    body_count: usize,
    has_footer: bool,
    rule: &str,
    ctx: DrawCtx,
) {
    if top_rule_y < area.bottom() {
        frame.render_widget(
            Paragraph::new(Line::styled(rule, ctx.theme.table_border)),
            Rect::new(area.x, top_rule_y, area.width, 1),
        );
    }
    if has_footer {
        let bottom_rule_y = top_rule_y
            .saturating_add(1)
            .saturating_add(u16::try_from(body_count.max(1)).unwrap_or(1));
        if bottom_rule_y < area.bottom() {
            frame.render_widget(
                Paragraph::new(Line::styled(rule, ctx.theme.table_border)),
                Rect::new(area.x, bottom_rule_y, area.width, 1),
            );
        }
    }
}

fn build_table_row<'a>(
    visible: &[usize],
    columns: &[TableCol],
    values: &'a [String],
    swatch: Option<(&'static str, Style)>,
    style: Style,
) -> Row<'a> {
    let cells = visible.iter().enumerate().map(|(pos, &col_idx)| {
        let text = values.get(col_idx).map_or("", String::as_str);
        if pos == 0
            && let Some((glyph, glyph_style)) = swatch
        {
            return Cell::from(Line::from(vec![
                Span::styled(glyph, glyph_style),
                Span::raw(" "),
                Span::styled(text, style),
            ]));
        }
        Cell::from(Line::styled(text, style).alignment(columns[col_idx].1))
    });
    Row::new(cells)
}

fn compute_table_widths(
    visible: &[usize],
    spec: &TableSpec,
    swatch_pad: usize,
    max_width: u16,
) -> Vec<u16> {
    let mut widths: Vec<usize> = visible
        .iter()
        .enumerate()
        .map(|(pos, &idx)| {
            let extra = if pos == 0 { swatch_pad } else { 0 };
            let mut w = spec.columns[idx].0.width();
            for row in &spec.rows {
                if let Some(cell) = row.get(idx) {
                    w = w.max(cell.width() + extra);
                }
            }
            if let Some(cell) = spec.footer.as_deref().and_then(|f| f.get(idx)) {
                w = w.max(cell.width());
            }
            w.max(1)
        })
        .collect();

    let budget = usize::from(max_width)
        .saturating_sub(usize::from(TABLE_COL_GAP) * widths.len().saturating_sub(1));
    let mut total: usize = widths.iter().sum();
    let min_col = usize::from(TABLE_MIN_COL_WIDTH);

    while total > budget {
        let Some((idx, &widest)) = widths.iter().enumerate().max_by_key(|&(_, w)| *w) else {
            break;
        };
        if widest <= 1 {
            break;
        }
        let shrink = if widest <= min_col {
            1
        } else {
            (total - budget).min(widest - min_col).max(1)
        };
        widths[idx] -= shrink;
        total -= shrink;
    }

    widths
        .into_iter()
        .map(|w| u16::try_from(w).unwrap_or(u16::MAX))
        .collect()
}

struct ContextTotals {
    used: u64,
    total: u64,
    free: u64,
    system: u64,
    conversation: u64,
    window: Option<u64>,
    fill_pct: Option<f64>,
}

fn build_context_lines(snapshot: &SessionContextSnapshot, width: u16, ctx: DrawCtx) -> Vec<String> {
    let conversation = snapshot
        .user_tokens
        .saturating_add(snapshot.assistant_tokens)
        .saturating_add(snapshot.compaction_summary_tokens)
        .saturating_add(snapshot.attachment_tokens);
    let effective_system = if snapshot.system_tokens > 0 {
        snapshot.system_tokens
    } else {
        snapshot
            .instructions_tokens
            .saturating_add(snapshot.skills_tokens)
            .saturating_add(snapshot.mcp_index_tokens)
    };
    let estimated_used = effective_system
        .saturating_add(snapshot.tool_schema_tokens)
        .saturating_add(conversation)
        .saturating_add(snapshot.tool_output_tokens)
        .saturating_add(snapshot.reasoning_tokens);
    let used = if snapshot.latest_context_tokens > 0 {
        snapshot.latest_context_tokens
    } else {
        estimated_used
    };
    let window = snapshot.context_window.filter(|&w| w > 0);
    let total = window.unwrap_or(used);
    let free = total.saturating_sub(used);
    let fill_pct = window.map(|w| ratio_pct(used, w));
    let (status_label, status_style, notice_icon, notice_style, notice_text) = match fill_pct {
        Some(pct) if pct > 80.0 => (
            "Near limit",
            ctx.theme.error,
            ctx.glyphs.notice_warning,
            ctx.theme.warn,
            "Context is near capacity. Run /compact [focus] to summarize history or /clear to reset.",
        ),
        Some(pct) if pct >= 60.0 => (
            "Caution",
            ctx.theme.warn,
            ctx.glyphs.notice_tip,
            ctx.theme.ok,
            "Context usage is elevated. Run /compact [focus] to reclaim space or /clear to reset.",
        ),
        _ => (
            "Healthy",
            ctx.theme.ok,
            ctx.glyphs.notice_tip,
            ctx.theme.ok,
            "Context usage is healthy. Run /compact [focus] to trim older history or /clear to reset.",
        ),
    };
    let totals = ContextTotals {
        used,
        total,
        free,
        system: effective_system,
        conversation,
        window,
        fill_pct,
    };

    let mut segments = vec![
        (effective_system, fg_only(ctx.theme.title)),
        (snapshot.tool_schema_tokens, fg_only(ctx.theme.accent)),
        (conversation, fg_only(ctx.theme.ok)),
        (snapshot.tool_output_tokens, fg_only(ctx.theme.warn)),
        (snapshot.reasoning_tokens, fg_only(ctx.theme.error)),
    ];
    if window.is_some() {
        segments.push((free, fg_only(ctx.theme.muted)));
    }

    let mut lines = render_context_meter(
        snapshot,
        &totals,
        (status_label, status_style),
        &segments,
        width,
        ctx,
    );
    let table = build_context_table_spec(snapshot, &totals, &segments, ctx);

    lines.push(String::new());
    lines.extend(render_table_lines(&table, width, ctx));
    lines.push(String::new());
    lines.extend(render_notice(
        notice_icon,
        notice_style,
        notice_text,
        width,
        ctx,
    ));
    lines
}

fn render_context_meter(
    snapshot: &SessionContextSnapshot,
    totals: &ContextTotals,
    (status_label, status_style): (&str, Style),
    segments: &[(u64, Style)],
    width: u16,
    ctx: DrawCtx,
) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let model_label = match &snapshot.provider {
        Some(provider) => format!("{} ({provider})", snapshot.model),
        None => snapshot.model.clone(),
    };
    let summary = match totals.fill_pct {
        Some(pct) => format!(
            "{} ({} / {})",
            format_pct(pct.clamp(0.0, 999.9)),
            format_tokens(totals.used),
            format_tokens(totals.total)
        ),
        None => format!("{} used (window unknown)", format_tokens(totals.used)),
    };

    let mut meter_lines: Vec<Line<'static>> = Vec::new();
    let badge = format!("[{status_label}]");
    let left_w = "Context Window".width() + ctx.glyphs.sep.width() + model_label.width();
    let right_w = badge.width() + 1 + summary.width();
    if left_w + 2 + right_w <= usize::from(width) {
        meter_lines.push(Line::from(vec![
            Span::styled("Context Window", ctx.theme.heading),
            Span::styled(format!("{}{model_label}", ctx.glyphs.sep), ctx.theme.muted),
            Span::raw(" ".repeat(usize::from(width).saturating_sub(left_w + right_w))),
            Span::styled(badge, status_style),
            Span::raw(" "),
            Span::styled(summary, ctx.theme.fg),
        ]));
    } else {
        meter_lines.push(section_heading_line(
            "Context Window",
            Some(&model_label),
            ctx,
        ));
        meter_lines.push(Line::from(vec![
            Span::styled(badge, status_style),
            Span::raw(" "),
            Span::styled(summary, ctx.theme.fg),
        ]));
    }
    if let Some(threshold) = snapshot.auto_compact_threshold_pct.map(f64::from) {
        meter_lines.push(meter_threshold_line(
            threshold,
            snapshot.compaction_threshold_tokens,
            usize::from(width),
            ctx,
        ));
    }
    meter_lines.push(meter_bar_line(
        totals.total,
        segments,
        usize::from(width),
        ctx,
    ));
    if snapshot.session_cache_read_tokens > 0 || snapshot.session_cache_write_tokens > 0 {
        let total_prompt = snapshot
            .session_input_tokens
            .saturating_add(snapshot.session_cache_read_tokens)
            .saturating_add(snapshot.session_cache_write_tokens);
        let hit_pct = format_pct(ratio_pct(snapshot.session_cache_read_tokens, total_prompt));
        let detail = format!(
            "{hit_pct} hit ({} read · {} write)",
            format_tokens(snapshot.session_cache_read_tokens),
            format_tokens(snapshot.session_cache_write_tokens),
        );
        meter_lines.push(Line::from(vec![
            Span::styled("Prompt cache", ctx.theme.muted),
            Span::styled(ctx.glyphs.sep, ctx.theme.muted),
            Span::styled(detail, ctx.theme.fg),
        ]));
    }

    let h = u16::try_from(meter_lines.len()).unwrap_or(1);
    render_widget_to_ansi(width, h, |frame| {
        frame.render_widget(Paragraph::new(meter_lines), frame.area());
    })
}

fn build_context_table_spec(
    snapshot: &SessionContextSnapshot,
    totals: &ContextTotals,
    segments: &[(u64, Style)],
    ctx: DrawCtx,
) -> TableSpec {
    let share_denom = if totals.total > 0 {
        totals.total
    } else {
        totals.used
    };
    let share = |t: u64| format_pct(ratio_pct(t, share_denom));
    let tool_defs = if snapshot.deferred_tools_loaded > 0 {
        format!(
            "{} tools ({} deferred loaded)",
            snapshot.tool_count, snapshot.deferred_tools_loaded
        )
    } else {
        format!("{} tools", snapshot.tool_count)
    };
    let tool_out = match &snapshot.largest_tool_output {
        Some((name, tokens)) => format!(
            "{} results · largest: {name} ({})",
            snapshot.tool_result_count,
            format_tokens(*tokens)
        ),
        None => format!("{} results", snapshot.tool_result_count),
    };
    let mut rows = vec![
        vec![
            "System prompt".into(),
            format_tokens(totals.system),
            share(totals.system),
            format_system_prompt_details(snapshot),
        ],
        vec![
            "Tool definitions".into(),
            format_tokens(snapshot.tool_schema_tokens),
            share(snapshot.tool_schema_tokens),
            tool_defs,
        ],
        vec![
            "Conversation messages".into(),
            format_tokens(totals.conversation),
            share(totals.conversation),
            format_conversation_details(snapshot),
        ],
        vec![
            "Tool outputs".into(),
            format_tokens(snapshot.tool_output_tokens),
            share(snapshot.tool_output_tokens),
            tool_out,
        ],
        vec![
            "Reasoning / thinking".into(),
            format_tokens(snapshot.reasoning_tokens),
            share(snapshot.reasoning_tokens),
            "Reasoning blocks".into(),
        ],
    ];
    if totals.window.is_some() {
        rows.push(vec![
            "Free space".into(),
            format_tokens(totals.free),
            share(totals.free),
            "Remaining context window".into(),
        ]);
    }
    let row_swatches = segments
        .iter()
        .enumerate()
        .map(|(i, &(_, style))| {
            Some((
                ctx.glyphs.meter_segments[i % ctx.glyphs.meter_segments.len()],
                style,
            ))
        })
        .collect();
    TableSpec {
        title: Some("Context Breakdown"),
        show_header: true,
        columns: &[
            ("Category", Alignment::Left, 0),
            ("Tokens", Alignment::Right, 0),
            ("Share", Alignment::Right, 1),
            ("Details", Alignment::Left, 2),
        ],
        rows,
        row_swatches,
        footer: Some(vec![
            "Total Used".to_owned(),
            format_tokens(totals.used),
            totals.fill_pct.map_or_else(|| "--".to_owned(), format_pct),
            totals.window.map_or_else(
                || "Window size unknown".to_owned(),
                |w| match snapshot.compaction_threshold_tokens {
                    Some(threshold) => format!(
                        "of {} window · compact at {}",
                        format_tokens(w),
                        format_tokens(threshold)
                    ),
                    None => format!("of {} window", format_tokens(w)),
                },
            ),
        ]),
    }
}

fn format_system_prompt_details(snapshot: &SessionContextSnapshot) -> String {
    if snapshot.skills_tokens == 0 && snapshot.mcp_index_tokens == 0 {
        return "Active system prompt".to_owned();
    }
    let mut parts = Vec::new();
    if snapshot.instructions_tokens > 0 {
        parts.push(format!(
            "instructions {}",
            format_tokens(snapshot.instructions_tokens)
        ));
    }
    if snapshot.skills_tokens > 0 {
        parts.push(format!("skills {}", format_tokens(snapshot.skills_tokens)));
    }
    if snapshot.mcp_index_tokens > 0 {
        parts.push(format!(
            "MCP index {}",
            format_tokens(snapshot.mcp_index_tokens)
        ));
    }
    parts.join(" · ")
}

fn format_conversation_details(snapshot: &SessionContextSnapshot) -> String {
    if snapshot.compaction_summary_tokens > 0 {
        format!(
            "{} user · {} assistant · summary {}",
            snapshot.user_turns,
            snapshot.assistant_messages,
            format_tokens(snapshot.compaction_summary_tokens)
        )
    } else {
        format!(
            "{} user · {} assistant",
            snapshot.user_turns, snapshot.assistant_messages
        )
    }
}

fn meter_threshold_line(
    threshold: f64,
    threshold_tokens: Option<u64>,
    width: usize,
    ctx: DrawCtx,
) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let clamped = threshold.clamp(0.0, 100.0);
    let marker_col = rounded_share_cells(clamped / 100.0, width.saturating_sub(1));
    let label = match threshold_tokens {
        Some(tokens) => format!("auto-compact {clamped:.0}% ({})", format_tokens(tokens)),
        None => format!("auto-compact {clamped:.0}%"),
    };
    let marker = ctx.glyphs.threshold_marker;

    if marker_col + marker.width() + 1 + label.width() <= width {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col)),
            Span::styled(marker, ctx.theme.warn),
            Span::raw(" "),
            Span::styled(label, ctx.theme.muted),
        ])
    } else if marker_col > label.width() {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col - label.width() - 1)),
            Span::styled(label, ctx.theme.muted),
            Span::raw(" "),
            Span::styled(marker, ctx.theme.warn),
        ])
    } else {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col)),
            Span::styled(marker, ctx.theme.warn),
        ])
    }
}

fn meter_bar_line(
    total: u64,
    segments: &[(u64, Style)],
    width: usize,
    ctx: DrawCtx,
) -> Line<'static> {
    let mut spans = Vec::new();
    let mut filled = 0usize;
    if total > 0 {
        for (idx, &(value, style)) in segments.iter().enumerate() {
            let share = (u64_to_f64(value) / u64_to_f64(total)).clamp(0.0, 1.0);
            let mut cells = rounded_share_cells(share, width);
            if value > 0 && cells == 0 && filled < width {
                cells = 1;
            }
            cells = cells.min(width.saturating_sub(filled));
            if cells > 0 {
                let glyph = ctx.glyphs.meter_segments[idx % ctx.glyphs.meter_segments.len()];
                spans.push(Span::styled(glyph.repeat(cells), style));
                filled += cells;
            }
        }
    }
    if filled < width {
        spans.push(Span::styled(
            ctx.glyphs.meter_empty.repeat(width - filled),
            ctx.theme.muted,
        ));
    }
    Line::from(spans)
}

fn render_notice(icon: &str, style: Style, text: &str, width: u16, ctx: DrawCtx) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let prefix = format!("{}{icon} ", ctx.glyphs.notice_bar);
    let prefix_w = u16::try_from(prefix.width()).unwrap_or(0);
    let body_w = usize::from(width.saturating_sub(prefix_w));
    if body_w == 0 {
        return render_widget_to_ansi(width, 1, |frame| {
            frame.render_widget(Paragraph::new(Line::styled(prefix, style)), frame.area());
        });
    }

    let mut line_count = 1usize;
    let mut col = 0usize;
    for word in text.split_whitespace() {
        let w = word.width();
        if col > 0 && col + 1 + w <= body_w {
            col += 1 + w;
        } else {
            if col > 0 {
                line_count += 1;
            }
            if w > body_w {
                line_count += (w - 1) / body_w;
                col = ((w - 1) % body_w) + 1;
            } else {
                col = w;
            }
        }
    }
    let height = u16::try_from(line_count).unwrap_or(u16::MAX).max(1);
    render_widget_to_ansi(width, height, |frame| {
        let cols = Layout::horizontal([Constraint::Length(prefix_w), Constraint::Min(1)])
            .split(frame.area());
        let mut lead = Vec::with_capacity(usize::from(height));
        lead.push(Line::styled(prefix, style));
        lead.extend((1..height).map(|_| Line::styled(ctx.glyphs.notice_bar, style)));
        frame.render_widget(Paragraph::new(lead), cols[0]);
        frame.render_widget(
            Paragraph::new(text)
                .style(ctx.theme.fg)
                .wrap(Wrap { trim: true }),
            cols[1],
        );
    })
}

fn section_heading_line(title: &str, subtitle: Option<&str>, ctx: DrawCtx) -> Line<'static> {
    let mut spans = vec![Span::styled(title.to_owned(), ctx.theme.heading)];
    if let Some(sub) = subtitle
        && !sub.is_empty()
    {
        spans.push(Span::styled(ctx.glyphs.sep, ctx.theme.muted));
        spans.push(Span::styled(sub.to_owned(), ctx.theme.muted));
    }
    Line::from(spans)
}

fn fg_only(mut style: Style) -> Style {
    style = style.remove_modifier(Modifier::UNDERLINED);
    style.bg = None;
    style
}

fn ratio_pct(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (u64_to_f64(part) / u64_to_f64(total)) * 100.0
    }
}

fn weighted_mean<T>(items: &[T], extract: impl Fn(&T) -> (u64, Option<f64>)) -> Option<f64> {
    let (mut w_sum, mut total) = (0u64, 0.0);
    for item in items {
        let (weight, value) = extract(item);
        if let Some(v) = value
            && weight > 0
        {
            w_sum = w_sum.saturating_add(weight);
            total += v * u64_to_f64(weight);
        }
    }
    (w_sum > 0).then(|| total / u64_to_f64(w_sum))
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
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "share is clamped to 0.0..=1.0 and product is bounded by width"
)]
fn rounded_share_cells(share: f64, width: usize) -> usize {
    ((share.clamp(0.0, 1.0) * width as f64).round() as usize).min(width)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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

    fn tab_plain(view: &StatsView, tab_idx: usize) -> String {
        view.tabs[tab_idx]
            .lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n")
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
                by_model: vec![ModelUsageSummary {
                    model: "test-model".to_owned(),
                    turns: 12,
                    share_pct: 100.0,
                    input_tokens: 120_000,
                    output_tokens: 30_000,
                    cache_read_tokens: 80_000,
                    cache_write_tokens: 10_000,
                    cache_hit_pct: Some(38.1),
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
    fn build_stats_view_emits_four_tabs_and_all_four_timeframe_filters() {
        let report = sample_report();
        let snapshot = sample_session_context(50_000, 200_000);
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

        let overview = tab_plain(&view, 0);
        assert!(overview.contains("Sessions"));
        assert!(overview.contains("Highlights"));
        assert!(overview.contains("Top Models"));

        let context = tab_plain(&view, 3);
        assert!(context.contains("Context Window"));
        assert!(context.contains("[Healthy]"));
        assert!(context.contains("Context Breakdown"));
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
        let view = build_stats_view(StatsRange::Day, &report, None, &narrow);
        assert_eq!(view.active_filter.as_deref(), Some("24h"));
        let models = tab_plain(&view, 1);
        assert!(!models.contains("TPS"));
        assert!(!models.contains('█'));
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
        );
        let unknown_window = tab_plain(&unknown_window_view, 3);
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
        );
        let known_window = tab_plain(&known_window_view, 3);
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
        );
        let plain_without_cache = tab_plain(&view_without_cache, 3);
        assert!(
            !plain_without_cache.contains("Prompt cache"),
            "expected Prompt cache line to be omitted when cache tokens are 0:\n{plain_without_cache}"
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
        );
        let plain_with_cache = tab_plain(&view_with_cache, 3);
        assert!(
            plain_with_cache.contains("Prompt cache"),
            "expected Prompt cache line:\n{plain_with_cache}"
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
        for (name, pct, width, expect_right_label) in [
            ("10_pct_wide", 10.0, 102, true),
            ("80_pct_wide", 80.0, 102, true),
            ("90_pct_wide", 90.0, 102, false),
            ("100_pct_wide", 100.0, 102, false),
            ("80_pct_narrow", 80.0, 30, false),
            ("50_pct_tiny", 50.0, 10, false),
        ] {
            let rendered =
                render_widget_to_ansi(u16::try_from(width).expect("width fits"), 1, |f| {
                    f.render_widget(
                        Paragraph::new(meter_threshold_line(pct, None, width, ctx)),
                        f.area(),
                    );
                });
            let plain = strip_ansi(&rendered[0]);
            assert!(
                plain.width() <= width,
                "case `{name}` overflowed width {width}: `{plain}`"
            );
            let expected_col = rounded_share_cells(pct / 100.0, width - 1);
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
    fn build_stats_view_never_overflows_viewport_width_including_narrow_widths() {
        let report = sample_report();
        let snapshot = sample_session_context(42_000, 200_000);
        for width in [1u16, 12, 15, 30, 60, 102] {
            let ctx = RenderContext {
                width,
                glyphs: GlyphsInput::default(),
                theme: StatsTheme::default(),
            };
            let view = build_stats_view(StatsRange::Month, &report, Some(&snapshot), &ctx);
            assert_eq!(view.tabs.len(), 4);
            for tab in &view.tabs {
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
}
