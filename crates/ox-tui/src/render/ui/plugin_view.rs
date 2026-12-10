//! Fullscreen interactive [`ox_core::plugin::PluginView`] renderer.

use std::fmt::Write as _;

use ox_core::plugin::{
    BarItem, ColumnAlign, HeatmapDay, KpiItem, MeterSegment, MeterStatus, MeterTone, NoticeTone,
    TableColumn, ViewBlock, ViewTab,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::hint_bar::{HintItem, hint_separator, render_interactive_hint_bar};
use crate::app::PluginViewState;
use crate::render::hit_map::{HitMap, HitTarget, PluginViewFooterAction};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_line};
use crate::style::config::{TuiConfig, TuiGlyphsConfig};
use crate::style::theme::{RenderCtx, Theme};

const WIDE_MIN_WIDTH: u16 = 100;
const MEDIUM_MIN_WIDTH: u16 = 80;
const BODY_PAD_X: u16 = 1;
const PAIR_GAP_WIDTH: usize = 3;
const TABLE_COL_GAP: usize = 2;
const TABLE_MIN_COL_WIDTH: usize = 4;
const HEATMAP_GUTTER_WIDTH: usize = 4;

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
    fn from_config(glyphs: &TuiGlyphsConfig) -> &'static Self {
        if glyphs.is_ascii() {
            &ASCII_GLYPHS
        } else if glyphs.is_nerd() {
            &NERD_GLYPHS
        } else {
            &UNICODE_GLYPHS
        }
    }
}

#[derive(Clone, Copy)]
struct BlockRenderCtx<'a> {
    theme: &'a Theme,
    glyphs: &'static ViewGlyphs,
    breakpoint: Breakpoint,
}

/// Renders a fullscreen [`PluginViewState`] into `content_area` and `footer_area`.
pub(super) fn render_plugin_view(
    state: &PluginViewState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let glyphs = ViewGlyphs::from_config(&config.glyphs);
    let breakpoint = Breakpoint::from_width(content_area.width);
    let block_ctx = BlockRenderCtx {
        theme: ctx.theme,
        glyphs,
        breakpoint,
    };

    let (header_area, top_divider, body_area, bottom_divider) = if content_area.height >= 4 {
        let [header, top, body, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(content_area);
        (header, Some(top), body, Some(bottom))
    } else {
        let [header, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(content_area);
        (header, None, body, None)
    };

    render_header(state, block_ctx, frame, header_area, hits);
    if let Some(area) = top_divider {
        render_divider(block_ctx, frame, area);
    }
    render_body(state, block_ctx, frame, body_area, hits);
    if let Some(area) = bottom_divider {
        render_divider(block_ctx, frame, area);
    }
    render_footer(state, block_ctx, frame, footer_area, hits);
}

fn render_header(
    state: &PluginViewState,
    ctx: BlockRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let total_width = usize::from(area.width);
    if total_width == 0 || area.height == 0 {
        return;
    }

    let pad = usize::from(BODY_PAD_X.min(area.width / 2));
    let inner_width = total_width.saturating_sub(pad * 2);
    if inner_width == 0 {
        return;
    }
    let inner_x = area.x.saturating_add(u16::try_from(pad).unwrap_or(0));

    let (tab_entries, right_pills, scope_text) = build_header_entries(state);
    let sep = hint_separator(ctx.glyphs.ascii);

    let tabs_width: usize = tab_entries
        .iter()
        .enumerate()
        .map(|(i, (_, text, _))| text.width() + usize::from(i > 0) * 2)
        .sum();

    let right_width: usize = if right_pills.is_empty() {
        scope_text.map_or(0, UnicodeWidthStr::width)
    } else {
        right_pills
            .iter()
            .enumerate()
            .map(|(i, (_, text, _))| text.width() + usize::from(i > 0))
            .sum()
    };

    let title_prefix = if state.view.title.is_empty() {
        String::new()
    } else {
        format!("{}{sep}", state.view.title)
    };
    let show_title = !title_prefix.is_empty()
        && title_prefix.width() + tabs_width + right_width + usize::from(right_width > 0) * 2
            <= inner_width;

    let mut spans: Vec<Span<'static>> = Vec::new();
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }

    let mut cursor = 0usize;
    if show_title {
        cursor += title_prefix.width();
        spans.push(Span::styled(title_prefix, ctx.theme.overlay.title));
    }

    let max_left = if right_width > 0 && right_width + 2 < inner_width {
        inner_width.saturating_sub(right_width + 2)
    } else {
        inner_width
    };

    cursor = push_header_tabs(
        tab_entries,
        cursor,
        max_left,
        inner_x,
        area,
        ctx,
        &mut spans,
        hits,
    );
    push_header_right(
        right_pills,
        right_width,
        scope_text,
        cursor,
        inner_width,
        inner_x,
        area,
        ctx,
        &mut spans,
        hits,
    );

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

type HeaderEntry = (usize, String, bool);

fn build_header_entries(
    state: &PluginViewState,
) -> (Vec<HeaderEntry>, Vec<HeaderEntry>, Option<&str>) {
    let active_tab = state.active_tab();
    let tab_entries: Vec<HeaderEntry> = state
        .view
        .tabs
        .iter()
        .enumerate()
        .map(|(idx, tab)| {
            let is_active = idx == state.active_tab;
            let text = if is_active {
                format!("[{} {}]", idx + 1, tab.label)
            } else {
                format!("{} {}", idx + 1, tab.label)
            };
            (idx, text, is_active)
        })
        .collect();

    let right_pills: Vec<HeaderEntry> =
        if active_tab.is_some_and(|tab| tab.filterable) && !state.view.filters.is_empty() {
            let active_filter_idx = state.active_filter_index();
            state
                .view
                .filters
                .iter()
                .enumerate()
                .map(|(idx, filter)| {
                    let is_active = active_filter_idx == Some(idx);
                    let text = if is_active {
                        format!("[{}]", filter.label)
                    } else {
                        filter.label.clone()
                    };
                    (idx, text, is_active)
                })
                .collect()
        } else {
            Vec::new()
        };

    let scope_text = if right_pills.is_empty() {
        active_tab.and_then(|tab| tab.scope_label.as_deref())
    } else {
        None
    };

    (tab_entries, right_pills, scope_text)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shares header cursor and hit-map state directly with render_header"
)]
fn push_header_tabs(
    tab_entries: Vec<(usize, String, bool)>,
    mut cursor: usize,
    max_left: usize,
    inner_x: u16,
    area: Rect,
    ctx: BlockRenderCtx<'_>,
    spans: &mut Vec<Span<'static>>,
    hits: &mut HitMap,
) -> usize {
    for (pos, (idx, text, is_active)) in tab_entries.into_iter().enumerate() {
        let gap = usize::from(pos > 0) * 2;
        if cursor + gap >= max_left {
            break;
        }
        if gap > 0 {
            spans.push(Span::raw("  "));
            cursor += gap;
        }
        let remaining = max_left.saturating_sub(cursor);
        let fitted = truncate_to_width(&text, remaining, ctx.glyphs.ascii);
        let fitted_w = fitted.width();
        if fitted_w == 0 {
            break;
        }
        let tab_rect = Rect::new(
            inner_x.saturating_add(u16::try_from(cursor).unwrap_or(u16::MAX)),
            area.y,
            u16::try_from(fitted_w).unwrap_or(u16::MAX),
            1,
        )
        .intersection(area);
        hits.push(tab_rect, HitTarget::PluginViewTab(idx));

        let style = if is_active {
            ctx.theme.overlay.selected
        } else {
            ctx.theme.chrome.muted
        };
        spans.push(Span::styled(fitted, style));
        cursor += fitted_w;
    }
    cursor
}

#[expect(
    clippy::too_many_arguments,
    reason = "shares header layout metrics and hit-map directly with render_header"
)]
fn push_header_right(
    right_pills: Vec<(usize, String, bool)>,
    right_width: usize,
    scope_text: Option<&str>,
    cursor: usize,
    inner_width: usize,
    inner_x: u16,
    area: Rect,
    ctx: BlockRenderCtx<'_>,
    spans: &mut Vec<Span<'static>>,
    hits: &mut HitMap,
) {
    let remaining_for_right = inner_width.saturating_sub(cursor);
    if !right_pills.is_empty() && remaining_for_right >= right_width + 2 {
        let spacer = remaining_for_right - right_width;
        spans.push(Span::raw(" ".repeat(spacer)));
        let mut pill_col = cursor + spacer;
        for (pos, (idx, text, is_active)) in right_pills.into_iter().enumerate() {
            if pos > 0 {
                spans.push(Span::raw(" "));
                pill_col += 1;
            }
            let pill_w = text.width();
            let pill_rect = Rect::new(
                inner_x.saturating_add(u16::try_from(pill_col).unwrap_or(u16::MAX)),
                area.y,
                u16::try_from(pill_w).unwrap_or(u16::MAX),
                1,
            )
            .intersection(area);
            hits.push(pill_rect, HitTarget::PluginViewFilter(idx));

            let style = if is_active {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.chrome.muted
            };
            spans.push(Span::styled(text, style));
            pill_col += pill_w;
        }
    } else if !right_pills.is_empty()
        && remaining_for_right >= 4
        && let Some((idx, text, _)) = right_pills.into_iter().find(|(_, _, active)| *active)
    {
        let fitted = truncate_to_width(
            &text,
            remaining_for_right.saturating_sub(1),
            ctx.glyphs.ascii,
        );
        let fitted_w = fitted.width();
        let spacer = remaining_for_right.saturating_sub(fitted_w);
        spans.push(Span::raw(" ".repeat(spacer)));
        let pill_col = cursor + spacer;
        let pill_rect = Rect::new(
            inner_x.saturating_add(u16::try_from(pill_col).unwrap_or(u16::MAX)),
            area.y,
            u16::try_from(fitted_w).unwrap_or(u16::MAX),
            1,
        )
        .intersection(area);
        hits.push(pill_rect, HitTarget::PluginViewFilter(idx));
        spans.push(Span::styled(fitted, ctx.theme.overlay.selected));
    } else if let Some(scope) = scope_text
        && remaining_for_right >= 3
    {
        let fitted = truncate_to_width(
            scope,
            remaining_for_right.saturating_sub(2),
            ctx.glyphs.ascii,
        );
        let spacer = remaining_for_right.saturating_sub(fitted.width());
        spans.push(Span::raw(" ".repeat(spacer)));
        spans.push(Span::styled(fitted, ctx.theme.chrome.muted));
    }
}

fn render_divider(ctx: BlockRenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let rule: String = std::iter::repeat_n(ctx.glyphs.rule_h, width).collect();
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(rule, ctx.theme.chrome.border))),
        area,
    );
}

fn render_body(
    state: &PluginViewState,
    ctx: BlockRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::PluginViewBodyPane);
    state.viewport_height.set(area.height);

    if area.width == 0 || area.height == 0 {
        state.max_scroll.set(0);
        return;
    }

    let pad = BODY_PAD_X.min(area.width / 2);
    let inner = Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    );
    if inner.width == 0 {
        state.max_scroll.set(0);
        return;
    }

    let lines = match state.active_tab() {
        Some(tab) => build_body_lines(tab, usize::from(inner.width), ctx),
        None => Vec::new(),
    };

    let viewport_rows = usize::from(inner.height);
    let max_scroll = u16::try_from(lines.len().saturating_sub(viewport_rows)).unwrap_or(u16::MAX);
    state.max_scroll.set(max_scroll);

    let effective_scroll = usize::from(state.scroll_offset.min(max_scroll));
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(effective_scroll)
        .take(viewport_rows)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_footer(
    state: &PluginViewState,
    ctx: BlockRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let pad = BODY_PAD_X.min(area.width / 2);
    let inner = Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let prefix = format!("/{}", state.command_name);
    let mut items: Vec<(HintItem<'_>, Option<HitTarget>)> = Vec::new();
    let tab_hint = if state.view.tabs.len() > 1 {
        Some(format!("Tab/1-{} switch", state.view.tabs.len()))
    } else {
        None
    };

    if let Some(ref hint) = tab_hint {
        items.push((HintItem::new(hint.as_str(), 2), None));
    }
    if state.can_cycle_filters() {
        items.push((
            HintItem::new("t filter", 1),
            Some(HitTarget::PluginViewAction(
                PluginViewFooterAction::CycleFilter,
            )),
        ));
    }
    items.push((HintItem::new("j/k scroll", 3), None));
    items.push((
        HintItem::new("r refresh", 4),
        Some(HitTarget::PluginViewAction(PluginViewFooterAction::Refresh)),
    ));
    items.push((
        HintItem::new("q/Esc close", 0),
        Some(HitTarget::PluginViewAction(PluginViewFooterAction::Close)),
    ));

    render_interactive_hint_bar(
        Some((&prefix, ctx.theme.overlay.title)),
        &items,
        ctx.theme.chrome.muted,
        ctx.glyphs.ascii,
        frame,
        inner,
        hits,
    );
}

fn build_body_lines(tab: &ViewTab, width: usize, ctx: BlockRenderCtx<'_>) -> Vec<Line<'static>> {
    if tab.blocks.is_empty() {
        return vec![Line::from(Span::styled(
            "No data available for this tab.",
            ctx.theme.chrome.muted,
        ))];
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut idx = 0usize;

    while idx < tab.blocks.len() {
        if !lines.is_empty() {
            lines.push(Line::default());
        }

        if ctx.breakpoint == Breakpoint::Wide
            && matches!(tab.blocks[idx], ViewBlock::Heatmap { .. })
            && matches!(
                tab.blocks.get(idx + 1),
                Some(ViewBlock::BarList { .. } | ViewBlock::Table { .. })
            )
            && width >= 60
        {
            let left_width = ((width - PAIR_GAP_WIDTH) * 52 / 100).max(28);
            let right_width = width.saturating_sub(left_width + PAIR_GAP_WIDTH);
            let left_lines = render_block(&tab.blocks[idx], left_width, ctx);
            let right_lines = render_block(&tab.blocks[idx + 1], right_width, ctx);
            lines.extend(zip_columns(&left_lines, &right_lines, left_width, ctx));
            idx += 2;
            continue;
        }

        lines.extend(render_block(&tab.blocks[idx], width, ctx));
        idx += 1;
    }

    lines
}

fn zip_columns(
    left: &[Line<'static>],
    right: &[Line<'static>],
    left_width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let row_count = left.len().max(right.len());
    let gap = format!(" {} ", ctx.glyphs.rule_v);
    let mut out = Vec::with_capacity(row_count);

    for row in 0..row_count {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let left_used = if let Some(line) = left.get(row) {
            let mut w = 0usize;
            for span in &line.spans {
                w += span.content.width();
                spans.push(span.clone());
            }
            w
        } else {
            0
        };
        if left_used < left_width {
            spans.push(Span::raw(" ".repeat(left_width - left_used)));
        }
        spans.push(Span::styled(gap.clone(), ctx.theme.chrome.border));
        if let Some(line) = right.get(row) {
            spans.extend(line.spans.iter().cloned());
        }
        out.push(Line::from(spans));
    }

    out
}

fn render_block(block: &ViewBlock, width: usize, ctx: BlockRenderCtx<'_>) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    match block {
        ViewBlock::KpiStrip { items } => render_kpi_strip(items, width, ctx),
        ViewBlock::Heatmap {
            title,
            subtitle,
            days,
            metric_label,
        } => render_heatmap(title, subtitle.as_deref(), days, metric_label, width, ctx),
        ViewBlock::BarList { title, items } => render_bar_list(title, items, width, ctx),
        ViewBlock::Table {
            title,
            columns,
            rows,
            footer,
        } => render_table(
            title.as_deref(),
            columns,
            rows,
            footer.as_deref(),
            width,
            ctx,
        ),
        ViewBlock::Meter {
            title,
            subtitle,
            total,
            used,
            unit,
            threshold_pct,
            status,
            segments,
        } => render_meter(
            title,
            subtitle.as_deref(),
            *total,
            *used,
            unit,
            *threshold_pct,
            *status,
            segments,
            width,
            ctx,
        ),
        ViewBlock::Notice { tone, text } => render_notice(*tone, text, width, ctx),
    }
}

fn render_kpi_strip(
    items: &[KpiItem],
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    if items.is_empty() {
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
            lines.push(Line::default());
        }
        let show_detail = chunk.iter().any(|item| item.detail.is_some());

        let mut label_spans = Vec::new();
        let mut value_spans = Vec::new();
        let mut detail_spans = Vec::new();

        for (i, item) in chunk.iter().enumerate() {
            if i > 0 {
                label_spans.push(Span::styled(sep.clone(), ctx.theme.chrome.border));
                value_spans.push(Span::styled(sep.clone(), ctx.theme.chrome.border));
                if show_detail {
                    detail_spans.push(Span::styled(sep.clone(), ctx.theme.chrome.border));
                }
            }
            label_spans.push(Span::styled(
                pad_left(&item.label, col_w, ctx.glyphs.ascii),
                ctx.theme.chrome.muted,
            ));
            value_spans.push(Span::styled(
                pad_left(&item.value, col_w, ctx.glyphs.ascii),
                ctx.theme.overlay.title.add_modifier(Modifier::BOLD),
            ));
            if show_detail {
                let detail = item.detail.as_deref().unwrap_or("");
                detail_spans.push(Span::styled(
                    pad_left(detail, col_w, ctx.glyphs.ascii),
                    ctx.theme.chrome.muted,
                ));
            }
        }

        lines.push(Line::from(label_spans));
        lines.push(Line::from(value_spans));
        if show_detail {
            lines.push(Line::from(detail_spans));
        }
    }

    lines
}

fn render_heatmap(
    title: &str,
    subtitle: Option<&str>,
    days: &[HeatmapDay],
    metric_label: &str,
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let mut lines = vec![section_heading(title, subtitle, width, ctx)];
    if days.is_empty() {
        lines.push(Line::from(Span::styled(
            "No activity data.",
            ctx.theme.chrome.muted,
        )));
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
        let mut spans = vec![Span::styled((*label).to_owned(), ctx.theme.chrome.muted)];
        for (week_idx, week) in visible_weeks.iter().enumerate() {
            if week_idx > 0 {
                spans.push(Span::raw(" "));
            }
            if let Some(day) = week.slots[dow] {
                let level = usize::from(day.level.min(4));
                let glyph = ctx.glyphs.heatmap_levels[level];
                spans.push(Span::styled(glyph, heatmap_level_style(level, ctx.theme)));
            } else {
                spans.push(Span::raw(" "));
            }
        }
        lines.push(Line::from(spans));
    }

    let mut legend_spans = vec![Span::styled("Less ", ctx.theme.chrome.muted)];
    for (level, glyph) in ctx.glyphs.heatmap_levels.iter().enumerate() {
        if level > 0 {
            legend_spans.push(Span::raw(" "));
        }
        legend_spans.push(Span::styled(*glyph, heatmap_level_style(level, ctx.theme)));
    }
    legend_spans.push(Span::styled(" More", ctx.theme.chrome.muted));
    if !metric_label.is_empty() {
        let suffix = format!(" ({metric_label})");
        let used: usize = legend_spans.iter().map(|s| s.content.width()).sum();
        if used + suffix.width() <= width {
            legend_spans.push(Span::styled(suffix, ctx.theme.chrome.muted));
        }
    }
    lines.push(Line::from(legend_spans));

    lines
}

struct HeatmapWeek<'a> {
    month: Option<u32>,
    slots: [Option<&'a HeatmapDay>; 7],
}

fn build_heatmap_weeks(days: &[HeatmapDay]) -> Vec<HeatmapWeek<'_>> {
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

fn build_month_header(
    weeks: &[HeatmapWeek<'_>],
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Option<Line<'static>> {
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
        Some(Line::from(Span::styled(header, ctx.theme.chrome.muted)))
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

/// Howard Hinnant's civil-from-days algorithm returning days since 1970-01-01 (Thursday).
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

fn heatmap_level_style(level: usize, theme: &Theme) -> Style {
    match level {
        0 => theme.chrome.muted,
        1 => theme.chrome.border_focused,
        2 => theme.markdown.link,
        3 => theme.tool.ok,
        _ => theme.tool.ok.add_modifier(Modifier::BOLD),
    }
}

fn render_bar_list(
    title: &str,
    items: &[BarItem],
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let mut lines = vec![section_heading(title, None, width, ctx)];
    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "No items.",
            ctx.theme.chrome.muted,
        )));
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
            Span::styled(
                pad_left(&item.label, effective_label_w, ctx.glyphs.ascii),
                ctx.theme.overlay.item,
            ),
            Span::raw("  "),
            Span::styled(
                ctx.glyphs.bar_filled.repeat(filled),
                ctx.theme.markdown.inline_code,
            ),
            Span::styled(ctx.glyphs.bar_empty.repeat(empty), ctx.theme.chrome.muted),
            Span::raw("  "),
            Span::styled(
                pad_right(&item.value_label, val_w, ctx.glyphs.ascii),
                ctx.theme.overlay.item,
            ),
        ];

        if detail_w > 0 {
            let detail = item.detail.as_deref().unwrap_or("");
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                pad_right(detail, detail_w, ctx.glyphs.ascii),
                ctx.theme.chrome.muted,
            ));
        }

        lines.push(Line::from(spans));
    }

    lines
}

fn render_table(
    title: Option<&str>,
    columns: &[TableColumn],
    rows: &[Vec<String>],
    footer: Option<&[String]>,
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(title) = title
        && !title.is_empty()
    {
        lines.push(section_heading(title, None, width, ctx));
    }
    if columns.is_empty() {
        return lines;
    }

    let max_priority = match ctx.breakpoint {
        Breakpoint::Wide => u8::MAX,
        Breakpoint::Medium => 2,
        Breakpoint::Narrow => 1,
    };
    let mut visible_indices: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, col)| col.priority <= max_priority)
        .map(|(idx, _)| idx)
        .collect();
    if visible_indices.is_empty()
        && let Some(min_priority) = columns.iter().map(|col| col.priority).min()
    {
        visible_indices = columns
            .iter()
            .enumerate()
            .filter(|(_, col)| col.priority == min_priority)
            .map(|(idx, _)| idx)
            .collect();
    }

    let col_widths = compute_table_widths(&visible_indices, columns, rows, footer, width);
    let total_table_w: usize =
        col_widths.iter().sum::<usize>() + TABLE_COL_GAP * col_widths.len().saturating_sub(1);

    let header_cells: Vec<&str> = visible_indices
        .iter()
        .map(|&idx| columns[idx].header.as_str())
        .collect();
    lines.push(format_table_row(
        &visible_indices,
        columns,
        &col_widths,
        &header_cells,
        ctx.theme.markdown.table_header,
        ctx.glyphs.ascii,
    ));

    let rule: String = std::iter::repeat_n(ctx.glyphs.rule_h, total_table_w.min(width)).collect();
    lines.push(Line::from(Span::styled(
        rule.clone(),
        ctx.theme.markdown.table_border,
    )));

    if rows.is_empty() {
        lines.push(Line::from(Span::styled("No rows.", ctx.theme.chrome.muted)));
    } else {
        for row in rows {
            let cells: Vec<&str> = visible_indices
                .iter()
                .map(|&idx| row.get(idx).map_or("", String::as_str))
                .collect();
            lines.push(format_table_row(
                &visible_indices,
                columns,
                &col_widths,
                &cells,
                ctx.theme.overlay.item,
                ctx.glyphs.ascii,
            ));
        }
    }

    if let Some(footer_row) = footer {
        lines.push(Line::from(Span::styled(
            rule,
            ctx.theme.markdown.table_border,
        )));
        let cells: Vec<&str> = visible_indices
            .iter()
            .map(|&idx| footer_row.get(idx).map_or("", String::as_str))
            .collect();
        lines.push(format_table_row(
            &visible_indices,
            columns,
            &col_widths,
            &cells,
            ctx.theme.overlay.title,
            ctx.glyphs.ascii,
        ));
    }

    lines
}

fn compute_table_widths(
    visible_indices: &[usize],
    columns: &[TableColumn],
    rows: &[Vec<String>],
    footer: Option<&[String]>,
    max_width: usize,
) -> Vec<usize> {
    let mut widths: Vec<usize> = visible_indices
        .iter()
        .map(|&idx| {
            let mut w = columns[idx].header.width();
            for row in rows {
                if let Some(cell) = row.get(idx) {
                    w = w.max(cell.width());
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
    visible_indices: &[usize],
    columns: &[TableColumn],
    col_widths: &[usize],
    cells: &[&str],
    style: Style,
    ascii: bool,
) -> Line<'static> {
    let mut spans = Vec::with_capacity(visible_indices.len() * 2);
    for (pos, (&col_idx, &col_w)) in visible_indices.iter().zip(col_widths.iter()).enumerate() {
        if pos > 0 {
            spans.push(Span::raw("  "));
        }
        let raw = cells.get(pos).copied().unwrap_or("");
        let formatted = match columns[col_idx].align {
            ColumnAlign::Left => pad_left(raw, col_w, ascii),
            ColumnAlign::Right => pad_right(raw, col_w, ascii),
        };
        spans.push(Span::styled(formatted, style));
    }
    Line::from(spans)
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors ViewBlock::Meter fields directly"
)]
fn render_meter(
    title: &str,
    subtitle: Option<&str>,
    total: u64,
    used: u64,
    unit: &str,
    threshold_pct: Option<f64>,
    status: MeterStatus,
    segments: &[MeterSegment],
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let (status_label, status_style) = meter_status_presentation(status, ctx.theme);
    let pct = (ratio_f64(used, total) * 100.0).clamp(0.0, 999.9);
    let summary = if unit.is_empty() {
        format!("{pct:.0}% ({used}/{total})")
    } else {
        format!("{pct:.0}% ({used}/{total} {unit})")
    };

    let mut lines = Vec::new();
    let mut header_spans = vec![Span::styled(title.to_owned(), ctx.theme.markdown.heading)];
    if let Some(sub) = subtitle
        && !sub.is_empty()
    {
        header_spans.push(Span::styled(
            format!("{}{sub}", hint_separator(ctx.glyphs.ascii)),
            ctx.theme.chrome.muted,
        ));
    }
    let left_w: usize = header_spans.iter().map(|s| s.content.width()).sum();
    let badge_text = format!("[{status_label}]");
    let right_w = badge_text.width() + 1 + summary.width();
    if left_w + 2 + right_w <= width {
        header_spans.push(Span::raw(" ".repeat(width - left_w - right_w)));
        header_spans.push(Span::styled(badge_text, status_style));
        header_spans.push(Span::raw(" "));
        header_spans.push(Span::styled(summary, ctx.theme.overlay.item));
        lines.push(Line::from(header_spans));
    } else {
        lines.push(section_heading(title, subtitle, width, ctx));
        lines.push(Line::from(vec![
            Span::styled(badge_text, status_style),
            Span::raw(" "),
            Span::styled(
                truncate_to_width(
                    &summary,
                    width.saturating_sub(status_label.len() + 3),
                    ctx.glyphs.ascii,
                ),
                ctx.theme.overlay.item,
            ),
        ]));
    }

    if let Some(threshold) = threshold_pct.filter(|pct| pct.is_finite()) {
        lines.push(render_meter_threshold(threshold, width, ctx));
    }
    lines.push(render_meter_bar(
        total,
        used,
        status_style,
        segments,
        width,
        ctx,
    ));
    if !segments.is_empty() {
        lines.extend(render_meter_legend(total, unit, segments, width, ctx));
    }

    lines
}

fn render_meter_threshold(threshold: f64, width: usize, ctx: BlockRenderCtx<'_>) -> Line<'static> {
    let clamped = threshold.clamp(0.0, 100.0);
    let marker_col = rounded_share_cells(clamped / 100.0, width.saturating_sub(1));
    let label = format!("auto-compact {clamped:.0}%");
    let marker = ctx.glyphs.threshold_marker;
    let marker_w = marker.width();
    if marker_col + marker_w + 1 + label.width() <= width {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col)),
            Span::styled(marker, ctx.theme.tool.running),
            Span::raw(" "),
            Span::styled(label, ctx.theme.chrome.muted),
        ])
    } else if marker_col > label.width() {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col - label.width() - 1)),
            Span::styled(label, ctx.theme.chrome.muted),
            Span::raw(" "),
            Span::styled(marker, ctx.theme.tool.running),
        ])
    } else {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col)),
            Span::styled(marker, ctx.theme.tool.running),
        ])
    }
}

fn render_meter_bar(
    total: u64,
    used: u64,
    status_style: Style,
    segments: &[MeterSegment],
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Line<'static> {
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
                bar_spans.push(Span::styled(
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
            bar_spans.push(Span::styled(
                ctx.glyphs.meter_segments[0].repeat(filled_cells),
                status_style,
            ));
        }
    }
    let free_cells = width.saturating_sub(filled_cells);
    if free_cells > 0 {
        bar_spans.push(Span::styled(
            ctx.glyphs.meter_empty.repeat(free_cells),
            ctx.theme.chrome.muted,
        ));
    }
    Line::from(bar_spans)
}

fn render_meter_legend(
    total: u64,
    unit: &str,
    segments: &[MeterSegment],
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let label_w = segments
        .iter()
        .map(|seg| seg.label.width())
        .max()
        .unwrap_or(0)
        .min(width / 2);
    let value_strings: Vec<String> = segments
        .iter()
        .map(|seg| {
            let seg_pct = ratio_f64(seg.value, total) * 100.0;
            let mut text = String::new();
            if unit.is_empty() {
                _ = write!(text, "{} ({seg_pct:.0}%)", seg.value);
            } else {
                _ = write!(text, "{} {unit} ({seg_pct:.0}%)", seg.value);
            }
            text
        })
        .collect();
    let val_w = value_strings
        .iter()
        .map(|s| s.width())
        .max()
        .unwrap_or(0)
        .min(width / 2);

    let mut lines = Vec::with_capacity(segments.len());
    for (idx, (seg, val_text)) in segments.iter().zip(value_strings.iter()).enumerate() {
        let glyph = ctx.glyphs.meter_segments[idx % ctx.glyphs.meter_segments.len()];
        let mut spans = vec![
            Span::styled(glyph, meter_tone_style(seg.tone, ctx.theme)),
            Span::raw(" "),
            Span::styled(
                pad_left(&seg.label, label_w, ctx.glyphs.ascii),
                ctx.theme.overlay.item,
            ),
            Span::raw("  "),
            Span::styled(
                pad_right(val_text, val_w, ctx.glyphs.ascii),
                ctx.theme.chrome.muted,
            ),
        ];
        if let Some(detail) = &seg.detail {
            let used_w: usize = spans.iter().map(|s| s.content.width()).sum();
            let rem = width.saturating_sub(used_w + 2);
            if rem >= 4 {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    truncate_to_width(detail, rem, ctx.glyphs.ascii),
                    ctx.theme.chrome.muted,
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn meter_status_presentation(status: MeterStatus, theme: &Theme) -> (&'static str, Style) {
    match status {
        MeterStatus::Healthy => ("Healthy", theme.tool.ok),
        MeterStatus::Caution => ("Caution", theme.tool.running),
        MeterStatus::NearLimit => ("Near limit", theme.tool.error),
    }
}

fn meter_tone_style(tone: MeterTone, theme: &Theme) -> Style {
    match tone {
        MeterTone::Primary => theme.overlay.title,
        MeterTone::Accent => theme.markdown.inline_code,
        MeterTone::Success => theme.tool.ok,
        MeterTone::Warning => theme.tool.running,
        MeterTone::Error => theme.tool.error,
        MeterTone::Muted => theme.chrome.muted,
    }
}

fn render_notice(
    tone: NoticeTone,
    text: &str,
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Vec<Line<'static>> {
    let (icon, style) = match tone {
        NoticeTone::Info => (ctx.glyphs.notice_info, ctx.theme.message.system),
        NoticeTone::Tip => (ctx.glyphs.notice_tip, ctx.theme.tool.ok),
        NoticeTone::Warning => (ctx.glyphs.notice_warning, ctx.theme.tool.running),
    };
    let prefix = format!("{}{icon} ", ctx.glyphs.notice_bar);
    let cont_prefix = format!(
        "{}{}",
        ctx.glyphs.notice_bar,
        " ".repeat(icon.width().saturating_add(1))
    );
    let options = WrapOptions::new(width)
        .initial_indent(vec![Span::styled(prefix, style)])
        .subsequent_indent(vec![Span::styled(cont_prefix, style)]);
    let body = Line::from(Span::styled(text.to_owned(), ctx.theme.overlay.item));
    wrap_line(&body, &options)
}

fn section_heading(
    title: &str,
    subtitle: Option<&str>,
    width: usize,
    ctx: BlockRenderCtx<'_>,
) -> Line<'static> {
    let mut spans = vec![Span::styled(
        truncate_to_width(title, width, ctx.glyphs.ascii),
        ctx.theme.markdown.heading,
    )];
    if let Some(sub) = subtitle
        && !sub.is_empty()
    {
        let sep = hint_separator(ctx.glyphs.ascii);
        let used = spans[0].content.width();
        let rem = width.saturating_sub(used + sep.width());
        if rem >= 3 {
            spans.push(Span::styled(sep, ctx.theme.chrome.muted));
            spans.push(Span::styled(
                truncate_to_width(sub, rem, ctx.glyphs.ascii),
                ctx.theme.chrome.muted,
            ));
        }
    }
    Line::from(spans)
}

fn pad_left(text: &str, width: usize, ascii: bool) -> String {
    let fitted = truncate_to_width(text, width, ascii);
    let pad = width.saturating_sub(fitted.width());
    format!("{fitted}{}", " ".repeat(pad))
}

fn pad_right(text: &str, width: usize, ascii: bool) -> String {
    let fitted = truncate_to_width(text, width, ascii);
    let pad = width.saturating_sub(fitted.width());
    format!("{}{fitted}", " ".repeat(pad))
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
mod tests;
