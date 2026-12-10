//! Minimal fullscreen chrome shell for [`crate::render::plugin_view_types::CachedPluginView`].

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::hint_bar::{HintItem, hint_separator, render_interactive_hint_bar};
use crate::app::PluginViewState;
use crate::render::hit_map::{HitMap, HitTarget, PluginViewFooterAction};
use crate::render::plugin_render::PLUGIN_VIEW_BODY_PAD_X;
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme};

#[derive(Clone, Copy)]
struct ShellRenderCtx<'a> {
    theme: &'a Theme,
    ascii: bool,
    rule_h: char,
}

impl<'a> ShellRenderCtx<'a> {
    fn new(theme: &'a Theme, config: &TuiConfig) -> Self {
        let ascii = config.glyphs.is_ascii();
        Self {
            theme,
            ascii,
            rule_h: if ascii { '-' } else { '─' },
        }
    }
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
    let shell_ctx = ShellRenderCtx::new(ctx.theme, config);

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

    render_header(state, shell_ctx, frame, header_area, hits);
    if let Some(area) = top_divider {
        render_divider(shell_ctx, frame, area);
    }
    let scroll_summary = render_body(state, shell_ctx, frame, body_area, hits);
    if let Some(area) = bottom_divider {
        render_divider(shell_ctx, frame, area);
    }
    render_footer(state, shell_ctx, scroll_summary, frame, footer_area, hits);
}

#[derive(Clone, Copy)]
struct ScrollSummary {
    first_row: usize,
    last_row: usize,
    total_rows: usize,
}

fn render_header(
    state: &PluginViewState,
    ctx: ShellRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let total_width = usize::from(area.width);
    if total_width == 0 || area.height == 0 {
        return;
    }

    let pad = usize::from(PLUGIN_VIEW_BODY_PAD_X.min(area.width / 2));
    let inner_width = total_width.saturating_sub(pad * 2);
    if inner_width == 0 {
        return;
    }
    let inner_x = area.x.saturating_add(u16::try_from(pad).unwrap_or(0));

    let (tab_entries, right_pills, scope_text) = build_header_entries(state);
    let sep = hint_separator(ctx.ascii);

    let right_width: usize = if right_pills.is_empty() {
        scope_text.map_or(0, UnicodeWidthStr::width)
    } else {
        right_pills
            .iter()
            .enumerate()
            .map(|(i, (_, text, _))| text.width() + usize::from(i > 0))
            .sum()
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }

    let max_left = if right_width > 0 && right_width + 2 < inner_width {
        inner_width.saturating_sub(right_width + 2)
    } else {
        inner_width
    };

    let mut cursor = 0usize;
    if state.view.single_tab_shorthand {
        if !state.view.title.is_empty() {
            let fitted = truncate_to_width(&state.view.title, max_left, ctx.ascii);
            cursor += fitted.width();
            spans.push(Span::styled(fitted, ctx.theme.overlay.title));
        }
        if let Some(sub) = state.view.subtitle.as_deref()
            && !sub.is_empty()
            && scope_text != Some(sub)
        {
            let rem = max_left.saturating_sub(cursor + sep.width());
            if rem >= 3 {
                if cursor > 0 {
                    spans.push(Span::styled(sep, ctx.theme.chrome.muted));
                    cursor += sep.width();
                }
                let fitted = truncate_to_width(sub, rem, ctx.ascii);
                cursor += fitted.width();
                spans.push(Span::styled(fitted, ctx.theme.chrome.muted));
            }
        }
    } else {
        let tabs_width: usize = tab_entries
            .iter()
            .enumerate()
            .map(|(i, (_, text, _))| text.width() + usize::from(i > 0) * 2)
            .sum();

        let title_prefix = if state.view.title.is_empty() {
            String::new()
        } else {
            format!("{}{sep}", state.view.title)
        };
        let show_title = !title_prefix.is_empty()
            && title_prefix.width() + tabs_width + right_width + usize::from(right_width > 0) * 2
                <= inner_width;
        if show_title {
            cursor += title_prefix.width();
            spans.push(Span::styled(title_prefix, ctx.theme.overlay.title));
        }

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
    }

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
    let tab_entries: Vec<HeaderEntry> = if state.view.single_tab_shorthand {
        Vec::new()
    } else {
        state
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
            .collect()
    };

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
        active_tab
            .and_then(|tab| tab.scope_label.as_deref())
            .or(state.view.subtitle.as_deref())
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
    ctx: ShellRenderCtx<'_>,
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
        let fitted = truncate_to_width(&text, remaining, ctx.ascii);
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
    ctx: ShellRenderCtx<'_>,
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
        let fitted = truncate_to_width(&text, remaining_for_right.saturating_sub(1), ctx.ascii);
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
        let fitted = truncate_to_width(scope, remaining_for_right.saturating_sub(2), ctx.ascii);
        let spacer = remaining_for_right.saturating_sub(fitted.width());
        spans.push(Span::raw(" ".repeat(spacer)));
        spans.push(Span::styled(fitted, ctx.theme.chrome.muted));
    }
}

fn render_divider(ctx: ShellRenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let rule: String = std::iter::repeat_n(ctx.rule_h, width).collect();
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(rule, ctx.theme.chrome.border))),
        area,
    );
}

fn render_body(
    state: &PluginViewState,
    ctx: ShellRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> Option<ScrollSummary> {
    hits.push(area, HitTarget::PluginViewBodyPane);
    state.viewport_height.set(area.height);

    if area.width == 0 || area.height == 0 {
        state.max_scroll.set(0);
        return None;
    }

    let pad = PLUGIN_VIEW_BODY_PAD_X.min(area.width / 2);
    let inner = Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    );
    if inner.width == 0 {
        state.max_scroll.set(0);
        return None;
    }

    let lines: &[Line<'static>] = state.active_tab().map_or(&[], |tab| tab.lines.as_slice());

    if lines.is_empty() {
        state.max_scroll.set(0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No data available for this tab.",
                ctx.theme.chrome.muted,
            ))),
            inner,
        );
        return None;
    }

    let viewport_rows = usize::from(inner.height);
    let total_rows = lines.len();
    let max_scroll = u16::try_from(total_rows.saturating_sub(viewport_rows)).unwrap_or(u16::MAX);
    state.max_scroll.set(max_scroll);

    let effective_scroll = usize::from(state.scroll_offset.min(max_scroll));
    let end = effective_scroll
        .saturating_add(viewport_rows)
        .min(total_rows);
    let visible: Vec<Line<'static>> = lines[effective_scroll..end].to_vec();
    frame.render_widget(Paragraph::new(visible), inner);

    if total_rows > viewport_rows {
        Some(ScrollSummary {
            first_row: effective_scroll + 1,
            last_row: end,
            total_rows,
        })
    } else {
        None
    }
}

fn render_footer(
    state: &PluginViewState,
    ctx: ShellRenderCtx<'_>,
    scroll_summary: Option<ScrollSummary>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let pad = PLUGIN_VIEW_BODY_PAD_X.min(area.width / 2);
    let inner = Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let scroll_text =
        scroll_summary.map(|s| format!("{}-{} / {}", s.first_row, s.last_row, s.total_rows));
    let scroll_w = scroll_text.as_deref().map_or(0, UnicodeWidthStr::width);

    let (hint_area, scroll_area) = if let Some(ref text) = scroll_text
        && usize::from(inner.width) > scroll_w + 12
    {
        let sw = u16::try_from(scroll_w).unwrap_or(0);
        let left = Rect::new(inner.x, inner.y, inner.width.saturating_sub(sw + 2), 1);
        let right = Rect::new(inner.x + inner.width - sw, inner.y, sw, 1);
        (left, Some((right, text.as_str())))
    } else {
        (inner, None)
    };

    let prefix = format!("/{}", state.command_name);
    let mut items: Vec<(HintItem<'_>, Option<HitTarget>)> = Vec::new();
    let tab_hint = if !state.view.single_tab_shorthand && state.view.tabs.len() > 1 {
        Some(format!("Tab/1-{} switch", state.view.tabs.len()))
    } else {
        None
    };

    if let Some(ref hint) = tab_hint {
        items.push((HintItem::new(hint.as_str(), 2), None));
    }
    if state.can_cycle_filters() {
        items.push((
            HintItem::new("[/] filter", 1),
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
    if let Some(custom_footer) = state.view.footer.as_deref() {
        items.push((HintItem::new(custom_footer, 5), None));
    }

    render_interactive_hint_bar(
        Some((&prefix, ctx.theme.overlay.title)),
        &items,
        ctx.theme.chrome.muted,
        ctx.ascii,
        frame,
        hint_area,
        hits,
    );

    if let Some((right_rect, text)) = scroll_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text.to_owned(),
                ctx.theme.chrome.muted,
            ))),
            right_rect,
        );
    }
}

#[cfg(test)]
mod tests;
