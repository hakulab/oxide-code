//! Rendering for the unified `Agents` dock pane.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::dock::DockFrame;
use super::hint_bar::{HintItem, fit_hint_bar, hint_separator, nav_vertical_key};
use super::primitives::{
    disclosure_chevron, highlight_selected_row, list_item_prefix, render_divider,
};
use crate::app::{
    AgentsRow, AgentsRowKind, AgentsRowStatus, App, FinishedTaskCounts, format_elapsed_compact,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_spans_to_width, truncate_to_width};
use crate::style::config::{TuiConfig, TuiGlyphsConfig};
use crate::style::theme::RenderCtx;

#[derive(Clone, Copy)]
pub(super) struct AgentsPaneRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) pane: DockFrame<'a>,
    pub(super) config: &'a TuiConfig,
}

pub(super) fn render_agents_pane(
    view: AgentsPaneRenderCtx<'_>,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    let inner = view.pane.inner;
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = view.app.agents_pane_rows();
    let show_footer = inner.height >= 4;
    let [list_area, footer_div, footer_area] = if show_footer {
        Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner)
    } else {
        [inner, Rect::ZERO, Rect::ZERO]
    };

    render_agents_list(view, &rows, frame, list_area, hits);

    if show_footer {
        render_divider(
            view.pane.border_style,
            view.pane.ascii,
            None,
            frame,
            footer_div,
        );
        render_agents_footer(view, &rows, frame, footer_area);
    }
}

fn render_agents_list(
    view: AgentsPaneRenderCtx<'_>,
    rows: &[AgentsRow],
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    let visible_rows = usize::from(area.height);
    if width == 0 || visible_rows == 0 || rows.is_empty() {
        _ = view.app.agents_pane().scroll.record_viewport(0, 0);
        return;
    }

    let total = rows.len();
    let agents_pane = view.app.agents_pane();
    let selected = agents_pane.selected.min(total - 1);
    let max_scroll = u16::try_from(total.saturating_sub(visible_rows)).unwrap_or(u16::MAX);
    let mut start = usize::from(agents_pane.scroll.record_viewport(area.height, max_scroll));
    if agents_pane.needs_scroll_to_selected.replace(false) {
        if selected < start {
            start = selected;
        } else if selected >= start.saturating_add(visible_rows) {
            start = selected.saturating_add(1).saturating_sub(visible_rows);
        }
        agents_pane
            .scroll
            .set_offset(u16::try_from(start).unwrap_or(max_scroll));
    }
    let end = start.saturating_add(visible_rows).min(total);

    let ascii = view.pane.ascii;
    let running_glyph = view
        .config
        .glyphs
        .tool_running_frame(view.app.spinner_tick());
    let focused_pane = view.pane.focused;

    let mut lines = Vec::with_capacity(end.saturating_sub(start));
    for (row_offset, idx) in (start..end).enumerate() {
        let row = &rows[idx];
        let is_selected = focused_pane && idx == selected;
        let line = format_agent_row(
            row,
            view.pane.ctx,
            view.config,
            running_glyph,
            width,
            is_selected,
            ascii,
        );
        lines.push(line);
        hits.push_row_span(area, row_offset, 0, width, HitTarget::AgentRow(idx));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn format_agent_row(
    row: &AgentsRow,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    running_glyph: &str,
    width: usize,
    is_selected: bool,
    ascii: bool,
) -> Line<'static> {
    let muted = ctx.theme.chrome.muted;
    let prefix: String = if row.is_focused_session && !is_selected {
        if ascii {
            "> ".to_owned()
        } else {
            "▸ ".to_owned()
        }
    } else {
        list_item_prefix(is_selected, 2, ascii)
    };

    let spans = match row.kind {
        AgentsRowKind::FinishedGroup { expanded, counts } => {
            build_finished_group_spans(&prefix, &config.glyphs, expanded, counts, ctx, ascii)
        }
        _ => build_session_or_task_spans(row, &prefix, ctx, config, running_glyph, width, ascii),
    };

    let fitted = truncate_spans_to_width(spans, width, ascii, muted);
    let line = Line::from(fitted);
    if is_selected {
        highlight_selected_row(line, width, ctx.theme.overlay.selected)
    } else {
        line
    }
}

fn build_session_or_task_spans(
    row: &AgentsRow,
    prefix: &str,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    running_glyph: &str,
    width: usize,
    ascii: bool,
) -> Vec<Span<'static>> {
    let muted = ctx.theme.chrome.muted;
    let prefix_style = if row.is_focused_session {
        ctx.theme.overlay.title
    } else {
        muted
    };
    let mut spans = vec![Span::styled(prefix.to_owned(), prefix_style)];

    let (status_glyph, status_style, mut name_style) = match row.status {
        AgentsRowStatus::Running => (
            running_glyph,
            ctx.theme.tool.running,
            ctx.theme.overlay.item,
        ),
        AgentsRowStatus::Failed => (
            config.glyphs.tool_error.as_str(),
            ctx.theme.tool.error,
            ctx.theme.tool.error,
        ),
        AgentsRowStatus::Cancelled => (config.glyphs.tool_error.as_str(), muted, muted),
        AgentsRowStatus::Completed => (config.glyphs.tool_ok.as_str(), ctx.theme.tool.ok, muted),
        AgentsRowStatus::Waiting => (if ascii { "o" } else { "○" }, muted, muted),
        AgentsRowStatus::Idle if row.is_focused_session => (
            if ascii { "*" } else { "●" },
            ctx.theme.overlay.title,
            ctx.theme.overlay.title,
        ),
        AgentsRowStatus::Idle => (if ascii { "." } else { "·" }, muted, ctx.theme.overlay.item),
    };

    if row.is_focused_session {
        name_style = name_style.add_modifier(Modifier::BOLD);
    }

    if !status_glyph.is_empty() {
        spans.push(Span::styled(format!("{status_glyph} "), status_style));
    }

    let clean_label = crate::sanitize_body_line(&row.label).into_owned();
    spans.push(Span::styled(clean_label, name_style));

    if row.has_unread {
        let dot = if ascii { " *" } else { " ●" };
        spans.push(Span::styled(dot, ctx.theme.tool.running));
    }

    if row.has_pending_permission {
        spans.push(Span::styled(
            " [! perm]",
            ctx.theme.tool.running.add_modifier(Modifier::BOLD),
        ));
    }

    if let Some(elapsed) = row.elapsed {
        let elapsed_text = format_elapsed_compact(elapsed);
        let used_w: usize = spans.iter().map(Span::width).sum();
        let needed = elapsed_text.width() + 2;
        if used_w + needed <= width {
            let gap = width - used_w - elapsed_text.width();
            spans.push(Span::styled(" ".repeat(gap), muted));
            spans.push(Span::styled(elapsed_text, muted));
        }
    } else if let Some(detail) = row.detail.as_deref() {
        let sep = config.glyphs.status_separator.as_str();
        let used_w: usize = spans.iter().map(Span::width).sum();
        let budget = width.saturating_sub(used_w + sep.width());
        if budget >= 3 {
            spans.push(Span::styled(sep.to_owned(), muted));
            spans.push(Span::styled(
                truncate_to_width(detail, budget, ascii),
                muted,
            ));
        }
    }

    spans
}

fn build_finished_group_spans(
    prefix: &str,
    glyphs: &TuiGlyphsConfig,
    expanded: bool,
    counts: FinishedTaskCounts,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Span<'static>> {
    let muted = ctx.theme.chrome.muted;
    let mut spans = vec![
        Span::styled(prefix.to_owned(), muted),
        Span::styled(disclosure_chevron(glyphs, expanded), muted),
        Span::styled("Finished (", muted),
    ];

    let sep = hint_separator(ascii);
    let mut first = true;
    let mut push_part = |text: String, style| {
        if !first {
            spans.push(Span::styled(sep, muted));
        }
        first = false;
        spans.push(Span::styled(text, style));
    };

    let FinishedTaskCounts {
        completed,
        failed,
        cancelled,
    } = counts;
    if completed > 0 {
        push_part(format!("{completed} ok"), muted);
    }
    if failed > 0 {
        push_part(format!("{failed} err"), ctx.theme.tool.error);
    }
    if cancelled > 0 {
        push_part(format!("{cancelled} stop"), muted);
    }
    spans.push(Span::styled(")", muted));
    spans
}

fn render_agents_footer(
    view: AgentsPaneRenderCtx<'_>,
    rows: &[AgentsRow],
    frame: &mut Frame,
    area: Rect,
) {
    let ascii = view.pane.ascii;
    let nav = nav_vertical_key(ascii);
    let nav_hint = format!("{nav} nav");
    let selected_row = rows.get(view.app.agents_pane().selected);

    let mut items = Vec::with_capacity(5);
    items.push(HintItem::new(&nav_hint, 2));
    match selected_row.map(|r| &r.kind) {
        Some(AgentsRowKind::FinishedGroup { expanded, .. }) => {
            items.push(HintItem::new(
                if *expanded {
                    "Enter hide"
                } else {
                    "Enter show"
                },
                0,
            ));
            items.push(HintItem::new("x clear", 3));
        }
        Some(AgentsRowKind::PluginTask { .. }) => {
            items.push(HintItem::new("Enter view", 0));
            if selected_row.is_some_and(|r| !r.status.is_finished()) {
                items.push(HintItem::new("k cancel", 3));
            } else {
                items.push(HintItem::new("x dismiss", 3));
            }
        }
        Some(AgentsRowKind::Subagent(_)) => {
            items.push(HintItem::new("Enter open", 0));
            if selected_row.is_some_and(|r| !r.status.is_finished()) {
                items.push(HintItem::new("k cancel", 3));
            } else {
                items.push(HintItem::new("x dismiss", 3));
            }
        }
        _ => {
            items.push(HintItem::new("Enter open", 0));
        }
    }
    items.push(HintItem::new("Esc main", 1));

    let line = fit_hint_bar(
        None,
        &items,
        view.pane.ctx.theme.chrome.muted,
        usize::from(area.width),
        ascii,
    );
    frame.render_widget(Paragraph::new(line), area);
}
