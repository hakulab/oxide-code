//! Renders the tabbed fullscreen ANSI view for `/stats`.

mod context;
mod heatmap;
mod table;
mod theme;

pub use ox_protocol::plugin::SessionContextSnapshot;
pub use ox_protocol::tui::{PluginViewPayload, ViewFilter, ViewTab};
use ox_tui_ansi::render_widget_to_ansi;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::UnicodeWidthStr as _;

use self::context::build_context_lines;
use self::heatmap::{render_heatmap_and_table_with_regions, render_heatmap_with_regions};
use self::table::{TableCol, TableSpec, render_table_lines, render_table_lines_with_regions};
use self::theme::{Breakpoint, DrawCtx, ViewGlyphs, fg_only};
pub use self::theme::{RenderContext, StatsTheme};
use crate::db::{
    CostCoverage, ModelUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsRange,
    StatsReport, SubagentSummary, ToolUsageSummary, UsageSummary, compute_share_pct,
};
use crate::format::{
    format_active_duration_ms, format_bytes, format_calls, format_cost_coverage, format_days,
    format_duration_ms, format_hour_range, format_nonzero_active_duration_ms, format_opt,
    format_pct, format_tokens, format_tps, format_tps_value, format_turns, format_weekday,
    shorten_project_labels,
};
use crate::metrics::summarize_tools;

const TOP_MODELS_LIMIT: usize = 5;

/// Fullscreen shell view payload serialized into `command/invoke` responses for `/stats`.
pub type StatsView = PluginViewPayload;

/// Column sort order for `/stats` breakdown tables, passed via `--sort <key>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsSort {
    /// Sort rows alphabetically by primary label (`name`).
    Name,
    /// Sort by total tokens descending (`tokens`).
    Tokens,
    /// Sort by turn count descending (`turns`).
    Turns,
    /// Sort by input tokens descending (`in`).
    Input,
    /// Sort by output tokens descending (`out`).
    Output,
    /// Sort by cache hit rate descending (`cache`).
    Cache,
    /// Sort by output tokens per second descending (`tps`).
    Tps,
    /// Sort by estimated cost descending (`cost`).
    Cost,
    /// Sort by session count descending (`sessions`).
    Sessions,
    /// Sort by active duration descending (`active`).
    Active,
    /// Sort by tool call count descending (`calls`).
    Calls,
    /// Sort by tool error rate descending (`errors`).
    Errors,
    /// Sort by tool average duration descending (`duration`).
    Duration,
    /// Sort by tool average output size descending (`output`).
    OutputBytes,
}

impl StatsSort {
    /// Parses a `--sort` value into a [`StatsSort`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "name" | "model" | "provider" | "project" | "tool" => Ok(Self::Name),
            "tokens" => Ok(Self::Tokens),
            "turns" => Ok(Self::Turns),
            "in" | "input" => Ok(Self::Input),
            "out" | "output_tokens" => Ok(Self::Output),
            "cache" => Ok(Self::Cache),
            "tps" => Ok(Self::Tps),
            "cost" => Ok(Self::Cost),
            "sessions" => Ok(Self::Sessions),
            "active" => Ok(Self::Active),
            "calls" | "share" => Ok(Self::Calls),
            "errors" | "err" => Ok(Self::Errors),
            "duration" | "time" => Ok(Self::Duration),
            "output" | "out_bytes" => Ok(Self::OutputBytes),
            other => Err(format!(
                "invalid --sort value {other:?}: expected one of name, tokens, turns, in, out, cache, tps, cost, sessions, active, calls, errors, duration, output"
            )),
        }
    }

    /// Returns the canonical `--sort` argument key for this sort order.
    #[must_use]
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Tokens => "tokens",
            Self::Turns => "turns",
            Self::Input => "in",
            Self::Output => "out",
            Self::Cache => "cache",
            Self::Tps => "tps",
            Self::Cost => "cost",
            Self::Sessions => "sessions",
            Self::Active => "active",
            Self::Calls => "calls",
            Self::Errors => "errors",
            Self::Duration => "duration",
            Self::OutputBytes => "output",
        }
    }
}

/// Builds a [`StatsView`] using the viewport width, glyphs, theme, and optional table sort order.
pub fn build_stats_view(
    range: StatsRange,
    report: &StatsReport,
    session_context: Option<&SessionContextSnapshot>,
    render_ctx: &RenderContext,
    sort: Option<StatsSort>,
) -> StatsView {
    let ctx = DrawCtx {
        theme: render_ctx.theme,
        glyphs: ViewGlyphs::from_glyphs(&render_ctx.glyphs),
        breakpoint: Breakpoint::from_width(render_ctx.width),
    };
    let width = render_ctx.width;
    let range_arg = range.filter_id();
    let filter_args = |id: &str| match sort {
        Some(sort) => format!("{id} --sort {}", sort.as_arg()),
        None => id.to_owned(),
    };
    let mut filters: Vec<ViewFilter> = [
        ("24h", "24h"),
        ("7d", "7d"),
        ("30d", "30d"),
        ("90d", "90d"),
        ("all", "All"),
    ]
    .into_iter()
    .map(|(id, label)| ViewFilter {
        id: id.to_owned(),
        label: label.to_owned(),
        args: filter_args(id),
    })
    .collect();
    if range.is_calendar_period() {
        let id = range_arg.as_ref().to_owned();
        filters.push(ViewFilter {
            args: filter_args(&id),
            id,
            label: range.label().into_owned(),
        });
    }

    PluginViewPayload {
        title: "Stats".to_owned(),
        filters,
        active_filter: Some(range_arg.as_ref().to_owned()),
        tabs: Some(vec![
            build_overview_tab(range, report, width, ctx),
            build_models_tab(range, &report.usage, width, ctx, sort),
            build_providers_tab(range, &report.usage, &report.by_provider, width, ctx, sort),
            build_projects_tab(range, &report.usage, &report.by_project, width, ctx, sort),
            build_subagents_tab(range, &report.usage, &report.subagents, width, ctx),
            build_tools_tab(range, &report.tools, width, ctx, sort),
            build_context_tab(session_context, width, ctx),
        ]),
        ..PluginViewPayload::default()
    }
}

fn build_overview_tab(
    range: StatsRange,
    report: &StatsReport,
    width: u16,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines = Vec::new();
    let mut regions = Vec::new();
    let usage = &report.usage;
    let sep = ctx.glyphs.sep;

    if usage.turns == 0 {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!("No usage events recorded for {}.", range.label()),
            width,
            ctx,
        ));
        if report.heatmap.iter().any(|day| day.value > 0) {
            lines.push(String::new());
            let heatmap_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
            let (hm_lines, hm_regions) = render_heatmap_with_regions(
                &report.heatmap,
                &report.daily_trends,
                width,
                ctx,
                heatmap_row,
            );
            lines.extend(hm_lines);
            regions.extend(hm_regions);
        }
    } else {
        lines.extend(render_kpi_strip(&build_kpi_items(usage, sep), width, ctx));
        lines.push(String::new());
        let highlights = build_highlights_spec(report);
        if report.heatmap.is_empty() {
            lines.extend(render_table_lines(&highlights, width, ctx));
        } else if ctx.breakpoint == Breakpoint::Wide {
            let (_, sep_w) = wide_vertical_divider(ctx);
            let left_w = wide_kpi_center_split_x(width, sep_w);
            let heatmap_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
            let (hm_lines, hm_regions) = render_heatmap_and_table_with_regions(
                &report.heatmap,
                &report.daily_trends,
                &highlights,
                width,
                left_w,
                ctx,
                heatmap_row,
            );
            lines.extend(hm_lines);
            regions.extend(hm_regions);
        } else {
            let heatmap_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
            let (hm_lines, hm_regions) = render_heatmap_with_regions(
                &report.heatmap,
                &report.daily_trends,
                width,
                ctx,
                heatmap_row,
            );
            lines.extend(hm_lines);
            regions.extend(hm_regions);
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
                        Some(format!(
                            "{}{sep}{}",
                            format_pct(m.share_pct),
                            format_turns(m.turns)
                        )),
                    )
                })
                .collect();
            lines.extend(render_bar_list("Top Models", &items, width, ctx));
        }
    }

    ViewTab {
        id: Some("overview".to_owned()),
        label: "Overview".to_owned(),
        scope_label: Some(range.label().into_owned()),
        filterable: true,
        lines,
        regions,
    }
}

#[derive(Clone, Copy)]
struct BreakdownTabMeta {
    id: &'static str,
    label: &'static str,
    empty_prefix: &'static str,
    bar_title: &'static str,
    sort_keys: &'static [Option<&'static str>],
}

const USAGE_BREAKDOWN_SORT_KEYS: &[Option<&str>] = &[
    Some("name"),
    Some("turns"),
    Some("in"),
    Some("out"),
    Some("cache"),
    Some("tps"),
    Some("cost"),
];

const PROJECT_SORT_KEYS: &[Option<&str>] = &[
    Some("name"),
    Some("sessions"),
    Some("turns"),
    Some("tokens"),
    Some("active"),
    Some("cost"),
];

const TOOL_SORT_KEYS: &[Option<&str>] = &[
    Some("name"),
    Some("calls"),
    Some("calls"),
    Some("errors"),
    Some("duration"),
    Some("output"),
];

fn build_models_tab(
    range: StatsRange,
    usage: &UsageSummary,
    width: u16,
    ctx: DrawCtx,
    sort: Option<StatsSort>,
) -> ViewTab {
    let mut models: Vec<&ModelUsageSummary> = usage.by_model.iter().collect();
    if let Some(sort) = sort {
        sort_models(&mut models, sort);
    }
    let items: Vec<BarItem> = models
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
    build_breakdown_tab(
        BreakdownTabMeta {
            id: "models",
            label: "Models",
            empty_prefix: "No model usage recorded",
            bar_title: "Token Share by Model",
            sort_keys: USAGE_BREAKDOWN_SORT_KEYS,
        },
        range,
        &items,
        &build_models_table_spec(usage, &models),
        width,
        ctx,
    )
}

fn build_providers_tab(
    range: StatsRange,
    usage: &UsageSummary,
    providers: &[ProviderUsageSummary],
    width: u16,
    ctx: DrawCtx,
    sort: Option<StatsSort>,
) -> ViewTab {
    let mut sorted: Vec<&ProviderUsageSummary> = providers.iter().collect();
    if let Some(sort) = sort {
        sort_providers(&mut sorted, sort);
    }
    let items: Vec<BarItem> = sorted
        .iter()
        .map(|p| {
            (
                p.provider.clone(),
                format_tokens(p.total_tokens()),
                (p.share_pct / 100.0).clamp(0.0, 1.0),
                Some(format_pct(p.share_pct)),
            )
        })
        .collect();
    build_breakdown_tab(
        BreakdownTabMeta {
            id: "providers",
            label: "Providers",
            empty_prefix: "No provider usage recorded",
            bar_title: "Token Share by Provider",
            sort_keys: USAGE_BREAKDOWN_SORT_KEYS,
        },
        range,
        &items,
        &build_providers_table_spec(usage, &sorted),
        width,
        ctx,
    )
}

fn build_projects_tab(
    range: StatsRange,
    usage: &UsageSummary,
    projects: &[ProjectUsageSummary],
    width: u16,
    ctx: DrawCtx,
    sort: Option<StatsSort>,
) -> ViewTab {
    let roots: Vec<Option<&str>> = projects.iter().map(|p| p.project_root.as_deref()).collect();
    let raw_labels = shorten_project_labels(&roots);
    let mut paired: Vec<(&ProjectUsageSummary, String)> = projects.iter().zip(raw_labels).collect();
    if let Some(sort) = sort {
        sort_projects(&mut paired, sort);
    }
    let items: Vec<BarItem> = paired
        .iter()
        .map(|(p, label)| {
            (
                label.clone(),
                format_tokens(p.total_tokens()),
                (p.share_pct / 100.0).clamp(0.0, 1.0),
                Some(format_pct(p.share_pct)),
            )
        })
        .collect();
    build_breakdown_tab(
        BreakdownTabMeta {
            id: "projects",
            label: "Projects",
            empty_prefix: "No project usage recorded",
            bar_title: "Token Share by Project",
            sort_keys: PROJECT_SORT_KEYS,
        },
        range,
        &items,
        &build_projects_table_spec(usage, &paired),
        width,
        ctx,
    )
}

fn build_breakdown_tab(
    meta: BreakdownTabMeta,
    range: StatsRange,
    items: &[BarItem],
    table: &TableSpec,
    width: u16,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines = Vec::new();
    let mut regions = Vec::new();
    if items.is_empty() {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!("{} for {}.", meta.empty_prefix, range.label()),
            width,
            ctx,
        ));
    } else {
        lines.extend(render_bar_list(meta.bar_title, items, width, ctx));
        lines.push(String::new());
        let table_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        let range_arg = range.filter_id();
        let (table_lines, table_regions) = render_table_lines_with_regions(
            table,
            width,
            ctx,
            table_row,
            meta.sort_keys,
            range_arg.as_ref(),
        );
        lines.extend(table_lines);
        regions.extend(table_regions);
    }

    ViewTab {
        id: Some(meta.id.to_owned()),
        label: meta.label.to_owned(),
        scope_label: Some(range.label().into_owned()),
        filterable: true,
        lines,
        regions,
    }
}

fn build_subagents_tab(
    range: StatsRange,
    usage: &UsageSummary,
    subagents: &SubagentSummary,
    width: u16,
    ctx: DrawCtx,
) -> ViewTab {
    let mut lines = Vec::new();
    if usage.turns == 0 {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!("No agent usage recorded for {}.", range.label()),
            width,
            ctx,
        ));
    } else {
        lines.extend(render_table_lines(
            &build_subagents_summary_table_spec(usage, subagents),
            width,
            ctx,
        ));
        lines.push(String::new());
        if subagents.by_profile.is_empty() {
            lines.extend(render_notice(
                ctx.glyphs.notice_info,
                ctx.theme.info,
                &format!("No subagent turns recorded for {}.", range.label()),
                width,
                ctx,
            ));
        } else {
            lines.extend(render_table_lines(
                &build_subagent_profiles_table_spec(subagents),
                width,
                ctx,
            ));
        }
    }

    ViewTab {
        id: Some("subagents".to_owned()),
        label: "Subagents".to_owned(),
        scope_label: Some(range.label().into_owned()),
        filterable: true,
        lines,
        regions: Vec::new(),
    }
}

fn build_tools_tab(
    range: StatsRange,
    tools: &[ToolUsageSummary],
    width: u16,
    ctx: DrawCtx,
    sort: Option<StatsSort>,
) -> ViewTab {
    let mut lines = Vec::new();
    let mut regions = Vec::new();
    if tools.is_empty() {
        lines.extend(render_notice(
            ctx.glyphs.notice_info,
            ctx.theme.info,
            &format!("No tool calls recorded for {}.", range.label()),
            width,
            ctx,
        ));
    } else {
        let mut sorted: Vec<&ToolUsageSummary> = tools.iter().collect();
        if let Some(sort) = sort {
            sort_tools(&mut sorted, sort);
        }
        let items: Vec<BarItem> = sorted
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

        let totals = summarize_tools(tools);
        let table = TableSpec {
            title: Some("Tool Breakdown"),
            show_header: true,
            fill_width: false,
            columns: &[
                ("Tool", Alignment::Left, 0),
                ("Calls", Alignment::Right, 0),
                ("Share", Alignment::Right, 1),
                ("Err %", Alignment::Right, 1),
                ("Avg Time", Alignment::Right, 2),
                ("Avg Out", Alignment::Right, 3),
            ],
            rows: sorted
                .iter()
                .map(|t| {
                    vec![
                        t.tool_name.clone(),
                        t.calls.to_string(),
                        format_pct(t.share_pct),
                        format_pct(t.error_pct),
                        format_opt(t.avg_duration_ms, format_duration_ms),
                        format_opt(t.avg_output_bytes, format_bytes),
                    ]
                })
                .collect(),
            row_swatches: Vec::new(),
            footer: Some(vec![
                "Total".to_owned(),
                totals.calls.to_string(),
                format_pct(100.0),
                format_pct(totals.error_pct.unwrap_or(0.0)),
                format_opt(totals.avg_duration_ms, format_duration_ms),
                format_opt(totals.avg_output_bytes, format_bytes),
            ]),
            post_footer_rows: Vec::new(),
        };
        let table_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        let range_arg = range.filter_id();
        let (table_lines, table_regions) = render_table_lines_with_regions(
            &table,
            width,
            ctx,
            table_row,
            TOOL_SORT_KEYS,
            range_arg.as_ref(),
        );
        lines.extend(table_lines);
        regions.extend(table_regions);
    }

    ViewTab {
        id: Some("tools".to_owned()),
        label: "Tools".to_owned(),
        scope_label: Some(range.label().into_owned()),
        filterable: true,
        lines,
        regions,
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
            "No active session context snapshot. Run /stats in an interactive session.",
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
        regions: Vec::new(),
    }
}

type KpiItem = (&'static str, String, Option<String>);
type BarItem = (String, String, f64, Option<String>);

fn build_kpi_items(usage: &UsageSummary, sep: &str) -> Vec<KpiItem> {
    let turns = if usage.error_turns > 0 {
        format!(
            "{}{sep}{} err",
            format_turns(usage.turns),
            usage.error_turns
        )
    } else {
        format_turns(usage.turns)
    };
    let tokens = format!(
        "{} in{sep}{} out",
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens)
    );
    let latency = match (usage.avg_duration_ms, usage.avg_ttft_ms) {
        (Some(d), Some(t)) => Some(format!(
            "avg {}{sep}TTFT {}",
            format_duration_ms(d),
            format_duration_ms(t)
        )),
        (Some(d), None) => Some(format!("avg {}", format_duration_ms(d))),
        (None, Some(t)) => Some(format!("TTFT {}", format_duration_ms(t))),
        (None, None) => None,
    };
    let cov = usage.cost_coverage();
    let fourth = match cov {
        CostCoverage::None | CostCoverage::Partial { cost_micros: 0, .. } => (
            "Output TPS",
            format_opt(usage.output_tps, format_tps),
            latency,
        ),
        CostCoverage::Partial { .. } | CostCoverage::Complete(_) => {
            let mut parts = Vec::new();
            if let CostCoverage::Partial {
                priced_turns,
                total_turns,
                ..
            } = cov
            {
                parts.push(format!("{priced_turns}/{total_turns} priced"));
            }
            if let Some(tps) = usage.output_tps {
                parts.push(format_tps(tps));
            }
            if let Some(lat) = latency {
                parts.push(lat);
            }
            let detail = (!parts.is_empty()).then(|| parts.join(sep));
            ("Est. Cost", format_cost_coverage(cov), detail)
        }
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
            format_opt(usage.cache_hit_pct, format_pct),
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
    let (sep, sep_w) = if ctx.breakpoint == Breakpoint::Wide {
        wide_vertical_divider(ctx)
    } else {
        let sep = format!("{} ", ctx.glyphs.rule_v);
        let sep_w = u16::try_from(sep.width()).unwrap_or(2);
        (sep, sep_w)
    };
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

fn wide_kpi_center_split_x(width: u16, sep_w: u16) -> u16 {
    let constraints = [
        Constraint::Fill(1),
        Constraint::Length(sep_w),
        Constraint::Fill(1),
        Constraint::Length(sep_w),
        Constraint::Fill(1),
        Constraint::Length(sep_w),
        Constraint::Fill(1),
    ];
    Layout::horizontal(constraints).split(Rect::new(0, 0, width, 1))[3].x
}

fn wide_vertical_divider(ctx: DrawCtx) -> (String, u16) {
    let sep = format!(" {} ", ctx.glyphs.rule_v);
    let width = u16::try_from(sep.width()).unwrap_or(3);
    (sep, width)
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
            let bar_w_u16 = cols[2].width;
            let bar_w = usize::from(bar_w_u16);
            if bar_w > 0 {
                let clamped = if share.is_finite() {
                    share.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut filled = rounded_share_cells(clamped, bar_w_u16);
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
    if report.usage.active_duration_ms > 0 {
        rows.push(vec![
            "Active time".to_owned(),
            format_active_duration_ms(report.usage.active_duration_ms),
        ]);
    }
    if let Some(hour) = report.activity_rhythm.peak_hour {
        let value = match report.activity_rhythm.peak_weekday {
            Some(weekday) => format!("{} ({})", format_hour_range(hour), format_weekday(weekday)),
            None => format_hour_range(hour),
        };
        rows.push(vec!["Peak hour".to_owned(), value]);
    }
    TableSpec {
        title: Some("Highlights"),
        show_header: false,
        fill_width: true,
        columns: &[
            ("Metric", Alignment::Left, 0),
            ("Value", Alignment::Right, 0),
        ],
        rows,
        row_swatches: Vec::new(),
        footer: None,
        post_footer_rows: Vec::new(),
    }
}

const fn usage_breakdown_columns(first_col: &'static str) -> [TableCol; 7] {
    [
        (first_col, Alignment::Left, 0),
        ("Turns", Alignment::Right, 1),
        ("In", Alignment::Right, 0),
        ("Out", Alignment::Right, 0),
        ("Cache %", Alignment::Right, 2),
        ("TPS", Alignment::Right, 3),
        ("Est. Cost", Alignment::Right, 2),
    ]
}

const MODEL_COLUMNS: &[TableCol] = &usage_breakdown_columns("Model");
const PROVIDER_COLUMNS: &[TableCol] = &usage_breakdown_columns("Provider");

fn format_usage_breakdown_row(
    label: String,
    turns: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_hit_pct: Option<f64>,
    output_tps: Option<f64>,
    cost: CostCoverage,
) -> Vec<String> {
    vec![
        label,
        turns.to_string(),
        format_tokens(input_tokens),
        format_tokens(output_tokens),
        format_opt(cache_hit_pct, format_pct),
        format_opt(output_tps, format_tps_value),
        format_cost_coverage(cost),
    ]
}

fn build_models_table_spec(usage: &UsageSummary, models: &[&ModelUsageSummary]) -> TableSpec {
    let rows = models
        .iter()
        .map(|m| {
            format_usage_breakdown_row(
                m.model.clone(),
                m.turns,
                m.input_tokens,
                m.output_tokens,
                m.cache_hit_pct,
                m.output_tps,
                m.cost_coverage(),
            )
        })
        .collect();
    build_usage_breakdown_table_spec("Model Breakdown", MODEL_COLUMNS, usage, rows)
}

fn build_providers_table_spec(
    usage: &UsageSummary,
    providers: &[&ProviderUsageSummary],
) -> TableSpec {
    let rows = providers
        .iter()
        .map(|p| {
            format_usage_breakdown_row(
                p.provider.clone(),
                p.turns,
                p.input_tokens,
                p.output_tokens,
                p.cache_hit_pct,
                p.output_tps,
                p.cost_coverage(),
            )
        })
        .collect();
    build_usage_breakdown_table_spec("Provider Breakdown", PROVIDER_COLUMNS, usage, rows)
}

fn build_usage_breakdown_table_spec(
    title: &'static str,
    columns: &'static [TableCol],
    usage: &UsageSummary,
    rows: Vec<Vec<String>>,
) -> TableSpec {
    TableSpec {
        title: Some(title),
        show_header: true,
        fill_width: false,
        columns,
        rows,
        row_swatches: Vec::new(),
        footer: Some(format_usage_breakdown_row(
            "Total".to_owned(),
            usage.turns,
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_hit_pct,
            usage.output_tps,
            usage.cost_coverage(),
        )),
        post_footer_rows: Vec::new(),
    }
}

fn build_projects_table_spec(
    usage: &UsageSummary,
    projects: &[(&ProjectUsageSummary, String)],
) -> TableSpec {
    TableSpec {
        title: Some("Project Breakdown"),
        show_header: true,
        fill_width: false,
        columns: &[
            ("Project", Alignment::Left, 0),
            ("Sessions", Alignment::Right, 2),
            ("Turns", Alignment::Right, 1),
            ("Tokens", Alignment::Right, 0),
            ("Active", Alignment::Right, 3),
            ("Est. Cost", Alignment::Right, 2),
        ],
        rows: projects
            .iter()
            .map(|(p, label)| {
                vec![
                    label.clone(),
                    p.sessions.to_string(),
                    p.turns.to_string(),
                    format_tokens(p.total_tokens()),
                    format_nonzero_active_duration_ms(p.active_duration_ms),
                    format_cost_coverage(p.cost_coverage()),
                ]
            })
            .collect(),
        row_swatches: Vec::new(),
        footer: Some(vec![
            "Total".to_owned(),
            usage.sessions.to_string(),
            usage.turns.to_string(),
            format_tokens(usage.total_tokens()),
            format_nonzero_active_duration_ms(usage.active_duration_ms),
            format_cost_coverage(usage.cost_coverage()),
        ]),
        post_footer_rows: Vec::new(),
    }
}

struct UsageSortKey<'a> {
    name: &'a str,
    turns: u64,
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    cache_hit_pct: Option<f64>,
    output_tps: Option<f64>,
    cost: CostCoverage,
}

fn cmp_usage_breakdown(
    a: &UsageSortKey<'_>,
    b: &UsageSortKey<'_>,
    sort: StatsSort,
) -> std::cmp::Ordering {
    let primary = match sort {
        StatsSort::Name => a.name.cmp(b.name),
        StatsSort::Turns => b.turns.cmp(&a.turns),
        StatsSort::Input => b.input_tokens.cmp(&a.input_tokens),
        StatsSort::Output => b.output_tokens.cmp(&a.output_tokens),
        StatsSort::Cache => opt_f64_desc(a.cache_hit_pct, b.cache_hit_pct),
        StatsSort::Tps => opt_f64_desc(a.output_tps, b.output_tps),
        StatsSort::Cost => cost_sort_key(b.cost).cmp(&cost_sort_key(a.cost)),
        _ => b.total_tokens.cmp(&a.total_tokens),
    };
    primary
        .then_with(|| b.total_tokens.cmp(&a.total_tokens))
        .then_with(|| a.name.cmp(b.name))
}

fn sort_models(models: &mut [&ModelUsageSummary], sort: StatsSort) {
    models.sort_by(|a, b| {
        let ka = UsageSortKey {
            name: &a.model,
            turns: a.turns,
            input_tokens: a.input_tokens,
            output_tokens: a.output_tokens,
            total_tokens: a.total_tokens(),
            cache_hit_pct: a.cache_hit_pct,
            output_tps: a.output_tps,
            cost: a.cost_coverage(),
        };
        let kb = UsageSortKey {
            name: &b.model,
            turns: b.turns,
            input_tokens: b.input_tokens,
            output_tokens: b.output_tokens,
            total_tokens: b.total_tokens(),
            cache_hit_pct: b.cache_hit_pct,
            output_tps: b.output_tps,
            cost: b.cost_coverage(),
        };
        cmp_usage_breakdown(&ka, &kb, sort)
    });
}

fn sort_providers(providers: &mut [&ProviderUsageSummary], sort: StatsSort) {
    providers.sort_by(|a, b| {
        let ka = UsageSortKey {
            name: &a.provider,
            turns: a.turns,
            input_tokens: a.input_tokens,
            output_tokens: a.output_tokens,
            total_tokens: a.total_tokens(),
            cache_hit_pct: a.cache_hit_pct,
            output_tps: a.output_tps,
            cost: a.cost_coverage(),
        };
        let kb = UsageSortKey {
            name: &b.provider,
            turns: b.turns,
            input_tokens: b.input_tokens,
            output_tokens: b.output_tokens,
            total_tokens: b.total_tokens(),
            cache_hit_pct: b.cache_hit_pct,
            output_tps: b.output_tps,
            cost: b.cost_coverage(),
        };
        cmp_usage_breakdown(&ka, &kb, sort)
    });
}

fn sort_projects(projects: &mut [(&ProjectUsageSummary, String)], sort: StatsSort) {
    projects.sort_by(|(a, a_label), (b, b_label)| {
        let primary = match sort {
            StatsSort::Name => a_label.cmp(b_label),
            StatsSort::Sessions => b.sessions.cmp(&a.sessions),
            StatsSort::Turns => b.turns.cmp(&a.turns),
            StatsSort::Active => b.active_duration_ms.cmp(&a.active_duration_ms),
            StatsSort::Cost => {
                cost_sort_key(b.cost_coverage()).cmp(&cost_sort_key(a.cost_coverage()))
            }
            _ => b.total_tokens().cmp(&a.total_tokens()),
        };
        primary
            .then_with(|| b.total_tokens().cmp(&a.total_tokens()))
            .then_with(|| a_label.cmp(b_label))
    });
}

fn sort_tools(tools: &mut [&ToolUsageSummary], sort: StatsSort) {
    tools.sort_by(|a, b| {
        let primary = match sort {
            StatsSort::Name => a.tool_name.cmp(&b.tool_name),
            StatsSort::Errors => b.error_pct.total_cmp(&a.error_pct),
            StatsSort::Duration => opt_f64_desc(a.avg_duration_ms, b.avg_duration_ms),
            StatsSort::OutputBytes => opt_f64_desc(a.avg_output_bytes, b.avg_output_bytes),
            _ => b.calls.cmp(&a.calls),
        };
        primary
            .then_with(|| b.calls.cmp(&a.calls))
            .then_with(|| a.tool_name.cmp(&b.tool_name))
    });
}

fn opt_f64_desc(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => y.total_cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cost_sort_key(cov: CostCoverage) -> i64 {
    match cov {
        CostCoverage::Complete(c) | CostCoverage::Partial { cost_micros: c, .. } => c,
        CostCoverage::None => i64::MIN,
    }
}

fn build_subagents_summary_table_spec(
    usage: &UsageSummary,
    subagents: &SubagentSummary,
) -> TableSpec {
    let total_tokens = usage.total_tokens();
    let total_turns = usage.turns;
    let rows = [
        ("Main", &subagents.main),
        ("Subagents", &subagents.subagent),
    ]
    .into_iter()
    .map(|(role, bucket)| {
        vec![
            role.to_owned(),
            bucket.turns.to_string(),
            format_tokens(bucket.total_tokens()),
            format_pct(compute_share_pct(
                bucket.total_tokens(),
                total_tokens,
                bucket.turns,
                total_turns,
            )),
            format_nonzero_active_duration_ms(bucket.active_duration_ms),
            format_cost_coverage(bucket.cost_coverage()),
        ]
    })
    .collect();

    TableSpec {
        title: Some("Main vs Subagents"),
        show_header: true,
        fill_width: false,
        columns: &[
            ("Role", Alignment::Left, 0),
            ("Turns", Alignment::Right, 1),
            ("Tokens", Alignment::Right, 0),
            ("Share", Alignment::Right, 1),
            ("Active", Alignment::Right, 3),
            ("Est. Cost", Alignment::Right, 2),
        ],
        rows,
        row_swatches: Vec::new(),
        footer: Some(vec![
            "Total".to_owned(),
            usage.turns.to_string(),
            format_tokens(total_tokens),
            format_pct(100.0),
            format_nonzero_active_duration_ms(usage.active_duration_ms),
            format_cost_coverage(usage.cost_coverage()),
        ]),
        post_footer_rows: Vec::new(),
    }
}

fn build_subagent_profiles_table_spec(subagents: &SubagentSummary) -> TableSpec {
    TableSpec {
        title: Some("Subagent Profiles"),
        show_header: true,
        fill_width: false,
        columns: &[
            ("Profile", Alignment::Left, 0),
            ("Turns", Alignment::Right, 1),
            ("Tokens", Alignment::Right, 0),
            ("Share", Alignment::Right, 1),
            ("Active", Alignment::Right, 3),
            ("Est. Cost", Alignment::Right, 2),
        ],
        rows: subagents
            .by_profile
            .iter()
            .map(|p| {
                vec![
                    p.agent_profile
                        .clone()
                        .unwrap_or_else(|| "(unnamed)".to_owned()),
                    p.turns.to_string(),
                    format_tokens(p.total_tokens()),
                    format_pct(p.share_pct),
                    format_nonzero_active_duration_ms(p.active_duration_ms),
                    format_cost_coverage(p.cost_coverage()),
                ]
            })
            .collect(),
        row_swatches: Vec::new(),
        footer: Some(vec![
            "Total".to_owned(),
            subagents.subagent.turns.to_string(),
            format_tokens(subagents.subagent.total_tokens()),
            format_pct(100.0),
            format_nonzero_active_duration_ms(subagents.subagent.active_duration_ms),
            format_cost_coverage(subagents.subagent.cost_coverage()),
        ]),
        post_footer_rows: Vec::new(),
    }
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

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "share is clamped to 0.0..=1.0 and product is bounded by u16 width"
)]
fn rounded_share_cells(share: f64, width: u16) -> usize {
    let scaled = (share.clamp(0.0, 1.0) * f64::from(width)).round();
    (scaled as usize).min(usize::from(width))
}

#[cfg(test)]
mod tests;
