use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::{OVERLAY_HORIZONTAL_CHROME, OverlayChrome, format_overlay_title, overlay_block};
use crate::input::dismiss::DismissPolicy;
use crate::input::overlay::PaletteEntry;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::ui::hint_bar::join_hints;
use crate::render::ui::primitives::{
    list_item_prefix, place_line_cursor, search_icon_prefix, slice_sanitized_input_window,
    visible_window,
};
use crate::render::wrapping::truncate_to_width;
use crate::style::theme::RenderCtx;

const MAX_OVERLAY_ITEMS: u16 = 6;
const MAX_OVERLAY_DETAIL_LINES: usize = 6;
const SEARCH_PLACEHOLDER: &str = "Type to filter...";

pub(super) fn searchable_list_height(count: usize, detail_count: usize, filterable: bool) -> u16 {
    let rows = u16::try_from(count)
        .unwrap_or(MAX_OVERLAY_ITEMS)
        .clamp(1, MAX_OVERLAY_ITEMS);
    let detail_rows = if detail_count == 0 {
        0
    } else {
        u16::try_from(detail_count.min(MAX_OVERLAY_DETAIL_LINES) + 1).unwrap_or(u16::MAX)
    };
    let chrome_rows = if filterable { 4 } else { 2 };
    rows.saturating_add(chrome_rows).saturating_add(detail_rows)
}

#[derive(Clone, Copy)]
pub(super) struct ListView<'a, T> {
    pub(super) title: &'a str,
    pub(super) query: &'a str,
    pub(super) cursor: usize,
    pub(super) selected: usize,
    pub(super) items: &'a [T],
    pub(super) details: &'a [String],
    pub(super) filterable: bool,
}

pub(super) fn render_select_overlay(
    view: ListView<'_, &str>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let dismiss = if view.filterable {
        DismissPolicy::EscOnly
    } else {
        DismissPolicy::EscOrQ
    };
    let cancel_hint = dismiss.hint_label("cancel");
    let hint = join_hints(&["Enter select", &cancel_hint], chrome.ascii);
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: &hint,
            query: view.query,
            cursor: view.cursor,
            empty_label: "(no matches)",
            selected: view.selected,
            items: view.items,
            details: view.details,
            filterable: view.filterable,
            search_icon: chrome.search_icon,
            ascii: chrome.ascii,
        },
        ctx,
        |visible, local_selected, inner_width, gutter_width| {
            visible
                .iter()
                .enumerate()
                .map(|(offset, item)| {
                    let is_selected = offset == local_selected;
                    let prefix = list_item_prefix(is_selected, gutter_width, chrome.ascii);
                    let prefix_w = prefix.width();
                    let style = if is_selected {
                        ctx.theme.overlay.selected
                    } else {
                        ctx.theme.overlay.item
                    };
                    let row_text = if inner_width > prefix_w {
                        format!(
                            "{prefix}{}",
                            truncate_to_width(item, inner_width - prefix_w, chrome.ascii)
                        )
                    } else {
                        truncate_to_width(&prefix, inner_width, chrome.ascii)
                    };
                    Line::from(Span::styled(row_text, style))
                })
                .collect()
        },
        frame,
        area,
        hits,
    );
}

#[derive(Clone, Copy)]
pub(super) struct InputOverlayView<'a> {
    pub(super) title: &'a str,
    pub(super) value: &'a str,
    pub(super) cursor: usize,
}

pub(super) fn render_input_overlay(
    view: InputOverlayView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let hint = join_hints(&["Enter confirm", "Esc cancel"], ascii);
    let block_title = format_overlay_title(
        view.title,
        &hint,
        usize::from(area.width.saturating_sub(2)),
        ascii,
    );
    let block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    let inner = block.inner(area);
    hits.push_selectable(inner);
    let max_width = usize::from(inner.width);
    let (visible, cursor_col) = slice_sanitized_input_window(view.value, view.cursor, max_width);
    let widget =
        Paragraph::new(Line::from(Span::styled(visible, ctx.theme.overlay.item))).block(block);
    frame.render_widget(widget, area);

    place_line_cursor(inner, cursor_col, frame);
}

pub(super) fn render_palette_overlay(
    view: ListView<'_, &PaletteEntry>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cancel_hint = DismissPolicy::EscOnly.hint_label("cancel");
    let hint = join_hints(&["Enter run", &cancel_hint], chrome.ascii);
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: &hint,
            query: view.query,
            cursor: view.cursor,
            empty_label: "(no matching commands)",
            selected: view.selected,
            items: view.items,
            details: &[],
            filterable: true,
            search_icon: chrome.search_icon,
            ascii: chrome.ascii,
        },
        ctx,
        |visible, local_selected, inner_width, gutter_width| {
            let name_col_width = visible
                .iter()
                .map(|entry| crate::sanitize_body_line(&entry.name).width())
                .max()
                .unwrap_or(0);
            visible
                .iter()
                .enumerate()
                .map(|(offset, entry)| {
                    let is_selected = offset == local_selected;
                    let prefix = list_item_prefix(is_selected, gutter_width, chrome.ascii);
                    let name_style = if is_selected {
                        ctx.theme.overlay.selected
                    } else {
                        ctx.theme.overlay.item
                    };
                    let detail_style = if is_selected {
                        ctx.theme.overlay.selected
                    } else {
                        ctx.theme.chrome.muted
                    };
                    fit_palette_row(
                        entry,
                        &prefix,
                        name_col_width,
                        inner_width,
                        name_style,
                        detail_style,
                        chrome.ascii,
                    )
                })
                .collect()
        },
        frame,
        area,
        hits,
    );
}

pub(super) fn fit_palette_row(
    entry: &PaletteEntry,
    prefix: &str,
    name_col_width: usize,
    inner_width: usize,
    name_style: Style,
    detail_style: Style,
    ascii: bool,
) -> Line<'static> {
    if inner_width == 0 {
        return Line::default();
    }
    let prefix_w = prefix.width();
    if prefix_w >= inner_width {
        return Line::from(Span::styled(
            truncate_to_width(prefix, inner_width, ascii),
            name_style,
        ));
    }

    let name = crate::sanitize_body_line(&entry.name);
    let description = crate::sanitize_body_line(&entry.description);
    let shortcut_text = entry
        .shortcut
        .as_ref()
        .map(|s| format!("  [{}]", crate::sanitize_body_line(s)));
    let shortcut_w = shortcut_text.as_deref().map_or(0, str::width);
    let pad = " ".repeat(name_col_width.saturating_sub(name.width()));

    if let Some(desc_budget) = inner_width.checked_sub(prefix_w + name_col_width + 2)
        && desc_budget > 0
    {
        let fits_shortcut = description.width() + shortcut_w <= desc_budget;
        let mut spans = vec![
            Span::styled(format!("{prefix}{name}{pad}"), name_style),
            Span::styled(
                format!("  {}", truncate_to_width(&description, desc_budget, ascii)),
                detail_style,
            ),
        ];
        if fits_shortcut && let Some(shortcut) = shortcut_text {
            spans.push(Span::styled(shortcut, detail_style));
        }
        return Line::from(spans);
    }

    let name_budget = inner_width - prefix_w;
    let name = truncate_to_width(&name, name_budget, ascii);
    Line::from(Span::styled(format!("{prefix}{name}"), name_style))
}

struct SearchableListSpec<'a, T> {
    title: &'a str,
    hint: &'a str,
    query: &'a str,
    cursor: usize,
    empty_label: &'a str,
    selected: usize,
    items: &'a [T],
    details: &'a [String],
    filterable: bool,
    search_icon: &'a str,
    ascii: bool,
}

fn render_searchable_list_overlay<T>(
    spec: &SearchableListSpec<'_, T>,
    ctx: RenderCtx<'_>,
    render_rows: impl FnOnce(&[T], usize, usize, usize) -> Vec<Line<'static>>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let title = format_overlay_title(
        spec.title,
        spec.hint,
        usize::from(area.width.saturating_sub(2)),
        spec.ascii,
    );
    let block = overlay_block(title, ctx.theme.chrome.border_focused, spec.ascii);
    let inner = block.inner(area);
    hits.push_selectable(inner);
    let inner_width = usize::from(area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME));
    let (mut lines, cursor_col) = if spec.filterable {
        let (bar_lines, col) = search_bar_lines(
            spec.query,
            spec.cursor,
            SEARCH_PLACEHOLDER,
            inner_width,
            ctx,
            spec.search_icon,
            spec.ascii,
        );
        (bar_lines, Some(col))
    } else {
        (Vec::new(), None)
    };
    let header_rows = lines.len();
    if spec.items.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width(spec.empty_label, inner_width, spec.ascii),
            ctx.theme.chrome.muted,
        )));
    } else {
        let max_visible = usize::from(MAX_OVERLAY_ITEMS);
        let clamped_selected = spec.selected.min(spec.items.len().saturating_sub(1));
        let range = visible_window(spec.items.len(), clamped_selected, max_visible);
        let start = range.start;
        let visible = &spec.items[range];
        let gutter_width = if spec.filterable {
            search_icon_prefix(spec.search_icon).width()
        } else {
            2
        };
        lines.extend(render_rows(
            visible,
            clamped_selected - start,
            inner_width,
            gutter_width,
        ));
        for offset in 0..visible.len() {
            hits.push_row_span(
                inner,
                header_rows + offset,
                0,
                usize::from(inner.width),
                HitTarget::OverlayListRow(start + offset),
            );
        }
    }
    if !spec.details.is_empty() && inner_width > 0 {
        let rule = if spec.ascii { "-" } else { "─" };
        lines.push(Line::from(Span::styled(
            rule.repeat(inner_width),
            ctx.theme.chrome.border,
        )));
        for detail in spec.details.iter().take(MAX_OVERLAY_DETAIL_LINES) {
            lines.push(Line::from(Span::styled(
                truncate_to_width(detail, inner_width, spec.ascii),
                ctx.theme.chrome.muted,
            )));
        }
    }
    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);

    if let Some(col) = cursor_col {
        place_line_cursor(inner, col, frame);
    }
}

fn search_bar_lines(
    query: &str,
    cursor: usize,
    placeholder: &str,
    inner_width: usize,
    ctx: RenderCtx<'_>,
    search_icon: &str,
    ascii: bool,
) -> (Vec<Line<'static>>, usize) {
    let icon_prefix = search_icon_prefix(search_icon);
    let icon_w = icon_prefix.width();
    let query_budget = inner_width.saturating_sub(icon_w);
    let (query_span, rel_cursor) = if query.is_empty() {
        (
            Span::styled(
                truncate_to_width(placeholder, query_budget, ascii),
                ctx.theme.chrome.muted,
            ),
            0,
        )
    } else {
        let (visible, rel_cursor) = slice_sanitized_input_window(query, cursor, query_budget);
        (Span::styled(visible, ctx.theme.overlay.item), rel_cursor)
    };
    let divider_ch = if ascii { "-" } else { "─" };
    let divider = divider_ch.repeat(inner_width);

    (
        vec![
            Line::from(vec![
                Span::styled(icon_prefix, ctx.theme.chrome.border_focused),
                query_span,
            ]),
            Line::from(Span::styled(divider, ctx.theme.chrome.border)),
        ],
        icon_w.saturating_add(rel_cursor),
    )
}
