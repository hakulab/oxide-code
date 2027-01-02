//! Minimal fullscreen chrome shell for [`crate::render::plugin_view_types::CachedPluginView`].

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::{HintItem, hint_separator, nav_vertical_key, render_interactive_hint_bar};
use super::primitives::{
    ScrollSummary, inset_x, render_divider, render_footer_with_scroll,
    render_fullscreen_notice_footer, render_scrolled_lines, split_fullscreen_content,
};
use crate::app::{FullscreenNotice, PluginViewState};
use crate::input::dismiss::DismissPolicy;
use crate::render::hit_map::{HitMap, HitTarget, PluginViewFooterAction};
use crate::render::plugin_render::PLUGIN_VIEW_BODY_PAD_X;
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme};

#[derive(Clone, Copy)]
pub(super) struct PluginViewRenderCtx<'a> {
    pub(super) state: &'a PluginViewState,
    pub(super) notice: Option<&'a FullscreenNotice>,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
}

#[derive(Clone, Copy)]
struct ShellRenderCtx<'a> {
    theme: &'a Theme,
    ascii: bool,
}

impl<'a> ShellRenderCtx<'a> {
    fn new(theme: &'a Theme, config: &TuiConfig) -> Self {
        Self {
            theme,
            ascii: config.glyphs.is_ascii(),
        }
    }
}

pub(super) fn render_plugin_view(
    view: PluginViewRenderCtx<'_>,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let shell_ctx = ShellRenderCtx::new(view.render.theme, view.config);
    let (header_area, top_divider, body_area, bottom_divider) =
        split_fullscreen_content(content_area);

    render_header(view.state, shell_ctx, frame, header_area, hits);
    if let Some(area) = top_divider {
        render_divider(
            shell_ctx.theme.chrome.border,
            shell_ctx.ascii,
            None,
            frame,
            area,
        );
    }
    let scroll_summary = render_body(view.state, shell_ctx, frame, body_area, hits);
    if let Some(area) = bottom_divider {
        render_divider(
            shell_ctx.theme.chrome.border,
            shell_ctx.ascii,
            None,
            frame,
            area,
        );
    }
    render_footer(view, scroll_summary, frame, footer_area, hits);
}

type HeaderEntry = (usize, String, bool);

fn render_header(
    state: &PluginViewState,
    ctx: ShellRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner = inset_x(area, PLUGIN_VIEW_BODY_PAD_X);
    let inner_width = usize::from(inner.width);
    if inner_width == 0 || inner.height == 0 {
        return;
    }

    let (tab_entries, right_pills, scope_text) = build_header_entries(state);
    let right_width = if right_pills.is_empty() {
        scope_text.map_or(0, str::width)
    } else {
        pill_strip_width(&right_pills, 1)
    };
    let tabs_width = pill_strip_width(&tab_entries, 2);
    let min_left = if state.view.single_tab_shorthand {
        state.view.title.width().clamp(1, 12)
    } else {
        tabs_width.max(1)
    };

    let (left_area, right_area) = if right_width > 0 && min_left + 2 + right_width <= inner_width {
        let right_w = u16::try_from(right_width).unwrap_or(inner.width);
        let [left, _, right] = Layout::horizontal([
            Constraint::Min(1),
            Constraint::Length(2),
            Constraint::Length(right_w),
        ])
        .areas(inner);
        (left, Some(right))
    } else {
        (inner, None)
    };

    let title_prefix = if state.view.single_tab_shorthand || state.view.title.is_empty() {
        String::new()
    } else {
        format!("{}{}", state.view.title, hint_separator(ctx.ascii))
    };
    let show_title = !title_prefix.is_empty()
        && title_prefix.width() + tabs_width + right_width + usize::from(right_width > 0) * 2
            <= inner_width;

    let used_left = render_header_left(
        state,
        &HeaderLeft {
            tabs: &tab_entries,
            title_prefix: show_title.then_some(title_prefix.as_str()),
            scope: scope_text,
        },
        ctx,
        frame,
        left_area,
        hits,
    );

    if let Some(right) = right_area {
        if !right_pills.is_empty() {
            let (spans, _) = render_pill_strip(
                &right_pills,
                1,
                HitTarget::PluginViewFilter,
                ctx,
                right,
                hits,
            );
            frame.render_widget(Paragraph::new(Line::from(spans)), right);
        } else if let Some(scope) = scope_text {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(scope, ctx.theme.chrome.muted)))
                    .alignment(Alignment::Right),
                right,
            );
        }
        return;
    }

    let remaining = inner_width.saturating_sub(used_left);
    if !right_pills.is_empty()
        && remaining >= 4
        && let Some((idx, text, _)) = right_pills.into_iter().find(|(_, _, active)| *active)
    {
        let fitted = truncate_to_width(&text, remaining.saturating_sub(1), ctx.ascii);
        let fitted_w = fitted.width();
        let col = inner_width.saturating_sub(fitted_w);
        hits.push_row_span(inner, 0, col, fitted_w, HitTarget::PluginViewFilter(idx));
        let pill_rect = right_subrect(inner, col, fitted_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, ctx.theme.overlay.selected))),
            pill_rect,
        );
    } else if let Some(scope) = scope_text
        && remaining >= 3
    {
        let fitted = truncate_to_width(scope, remaining.saturating_sub(2), ctx.ascii);
        let fitted_w = fitted.width();
        let col = inner_width.saturating_sub(fitted_w);
        let scope_rect = right_subrect(inner, col, fitted_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, ctx.theme.chrome.muted))),
            scope_rect,
        );
    }
}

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

fn pill_strip_width(entries: &[HeaderEntry], gap: usize) -> usize {
    entries
        .iter()
        .enumerate()
        .map(|(i, (_, text, _))| text.width() + usize::from(i > 0) * gap)
        .sum()
}

struct HeaderLeft<'a> {
    tabs: &'a [HeaderEntry],
    title_prefix: Option<&'a str>,
    scope: Option<&'a str>,
}

fn render_header_left(
    state: &PluginViewState,
    left: &HeaderLeft<'_>,
    ctx: ShellRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> usize {
    let sep = hint_separator(ctx.ascii);
    let max_left = usize::from(area.width);
    let mut spans = Vec::new();
    let mut cursor = 0usize;

    if state.view.single_tab_shorthand {
        if !state.view.title.is_empty() {
            let fitted = truncate_to_width(&state.view.title, max_left, ctx.ascii);
            cursor += fitted.width();
            spans.push(Span::styled(fitted, ctx.theme.overlay.title));
        }
        if let Some(sub) = state.view.subtitle.as_deref()
            && !sub.is_empty()
            && left.scope != Some(sub)
        {
            let sep_w = if cursor > 0 { sep.width() } else { 0 };
            let rem = max_left.saturating_sub(cursor + sep_w);
            if rem >= 3 {
                if cursor > 0 {
                    spans.push(Span::styled(sep, ctx.theme.chrome.muted));
                    cursor += sep_w;
                }
                let fitted = truncate_to_width(sub, rem, ctx.ascii);
                cursor += fitted.width();
                spans.push(Span::styled(fitted, ctx.theme.chrome.muted));
            }
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return cursor;
    }

    let tabs_area = if let Some(title_prefix) = left.title_prefix {
        let title_w = title_prefix.width();
        cursor += title_w;
        spans.push(Span::styled(
            title_prefix.to_owned(),
            ctx.theme.overlay.title,
        ));
        let title_u16 = u16::try_from(title_w).unwrap_or(area.width);
        let [_, rest] =
            Layout::horizontal([Constraint::Length(title_u16), Constraint::Min(0)]).areas(area);
        rest
    } else {
        area
    };

    let (tab_spans, tabs_used) =
        render_pill_strip(left.tabs, 2, HitTarget::PluginViewTab, ctx, tabs_area, hits);
    spans.extend(tab_spans);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    cursor + tabs_used
}

fn render_pill_strip(
    entries: &[HeaderEntry],
    gap: usize,
    target: impl Fn(usize) -> HitTarget,
    ctx: ShellRenderCtx<'_>,
    area: Rect,
    hits: &mut HitMap,
) -> (Vec<Span<'static>>, usize) {
    let max_width = usize::from(area.width);
    let mut spans = Vec::new();
    let mut cursor = 0usize;

    for (pos, (idx, text, is_active)) in entries.iter().enumerate() {
        let sep_w = usize::from(pos > 0) * gap;
        if cursor + sep_w >= max_width {
            break;
        }
        if sep_w > 0 {
            spans.push(Span::raw(" ".repeat(sep_w)));
            cursor += sep_w;
        }
        let fitted = truncate_to_width(text, max_width - cursor, ctx.ascii);
        let fitted_w = fitted.width();
        if fitted_w == 0 {
            break;
        }
        hits.push_row_span(area, 0, cursor, fitted_w, target(*idx));
        let style = if *is_active {
            ctx.theme.overlay.selected
        } else {
            ctx.theme.chrome.muted
        };
        spans.push(Span::styled(fitted, style));
        cursor += fitted_w;
    }

    (spans, cursor)
}

fn right_subrect(area: Rect, col: usize, width: usize) -> Rect {
    Rect::new(
        area.x
            .saturating_add(u16::try_from(col).unwrap_or(u16::MAX)),
        area.y,
        u16::try_from(width).unwrap_or(u16::MAX),
        1,
    )
    .intersection(area)
}

fn render_body(
    state: &PluginViewState,
    ctx: ShellRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> Option<ScrollSummary> {
    if area.width == 0 || area.height == 0 {
        _ = state.scroll.record_viewport(0, 0);
        return None;
    }

    let inner = inset_x(area, PLUGIN_VIEW_BODY_PAD_X);
    if inner.width == 0 {
        _ = state.scroll.record_viewport(area.height, 0);
        return None;
    }
    hits.push_selectable(inner);

    let Some(tab) = state.active_tab() else {
        _ = state.scroll.record_viewport(area.height, 0);
        return None;
    };
    let lines = tab.lines.as_slice();

    if lines.is_empty() {
        _ = state.scroll.record_viewport(area.height, 0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No data available for this tab.",
                ctx.theme.chrome.muted,
            ))),
            inner,
        );
        return None;
    }

    let summary = render_scrolled_lines(lines, &state.scroll, frame, inner);
    let scroll_offset = state.scroll.offset();
    let rendered_end = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let visible_end = scroll_offset.saturating_add(inner.height).min(rendered_end);
    for (idx, region) in tab.regions.iter().enumerate() {
        let local = region.local_area;
        let vis_top = local.y.max(scroll_offset);
        let vis_bot = local.y.saturating_add(local.height).min(visible_end);
        if vis_top < vis_bot {
            hits.push_local(
                inner,
                Rect::new(
                    local.x,
                    vis_top - scroll_offset,
                    local.width,
                    vis_bot - vis_top,
                ),
                HitTarget::PluginViewBodyRegion(idx),
            );
        }
    }

    summary
}

fn render_footer(
    view: PluginViewRenderCtx<'_>,
    scroll_summary: Option<ScrollSummary>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner = inset_x(area, PLUGIN_VIEW_BODY_PAD_X);
    render_footer_with_scroll(
        scroll_summary,
        view.render.theme.chrome.muted,
        frame,
        inner,
        |frame, hint_area| {
            if let Some(notice) = view.notice {
                render_fullscreen_notice_footer(notice, view.render, view.config, frame, hint_area);
            } else {
                let ascii = view.config.glyphs.is_ascii();
                let nav = nav_vertical_key(ascii);
                let scroll_hint = format!("{nav} scroll");
                let command_prefix = view.config.input.triggers.command;
                let command_name = &view.state.command_name;
                let prefix = format!("{command_prefix}{command_name}");
                let mut items: Vec<(HintItem<'_>, Option<HitTarget>)> = Vec::new();
                let tab_hint =
                    if !view.state.view.single_tab_shorthand && view.state.view.tabs.len() > 1 {
                        Some(format!("Tab/1-{} switch", view.state.view.tabs.len()))
                    } else {
                        None
                    };

                if let Some(ref hint) = tab_hint {
                    items.push((HintItem::new(hint.as_str(), 2), None));
                }
                if view.state.can_cycle_filters() {
                    items.push((
                        HintItem::new("[/] filter", 1),
                        Some(HitTarget::PluginViewAction(
                            PluginViewFooterAction::CycleFilter,
                        )),
                    ));
                }
                items.push((HintItem::new(&scroll_hint, 3), None));
                items.push((
                    HintItem::new("c copy", 4),
                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Copy)),
                ));
                items.push((
                    HintItem::new("r refresh", 5),
                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Refresh)),
                ));
                let close_hint = DismissPolicy::EscOrQ.hint_label("close");
                items.push((
                    HintItem::new(&close_hint, 0),
                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Close)),
                ));
                if let Some(custom_footer) = view.state.view.footer.as_deref() {
                    items.push((HintItem::new(custom_footer, 6), None));
                }

                render_interactive_hint_bar(
                    Some((&prefix, view.render.theme.overlay.title)),
                    &items,
                    view.render.theme.chrome.muted,
                    ascii,
                    frame,
                    hint_area,
                    hits,
                );
            }
        },
    );
}
