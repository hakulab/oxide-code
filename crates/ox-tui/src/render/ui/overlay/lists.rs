//! Searchable list, command palette, help, and single-line input overlay renderers.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::{
    OVERLAY_HORIZONTAL_CHROME, OverlayChrome, apply_overlay_footer, format_overlay_title,
    list_position_indicator, overlay_block, overlay_block_padded,
};
use crate::input::overlay::{HelpAction, HelpEntry, PaletteEntry, PaletteTarget};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::ui::hint_bar::{join_hints, nav_vertical_key};
use crate::render::ui::primitives::{
    list_item_prefix, place_line_cursor, search_icon_prefix, slice_sanitized_input_window,
    visible_window,
};
use crate::render::wrapping::{truncate_to_width, wrap_lines};
use crate::style::theme::RenderCtx;

const MAX_OVERLAY_ITEMS: u16 = 6;
const MAX_OVERLAY_DETAIL_LINES: usize = 6;
const LIST_VERTICAL_PADDING: u16 = 1;
const SEARCH_PLACEHOLDER: &str = "Type to filter...";

pub(super) fn searchable_list_height(
    count: usize,
    detail_count: usize,
    filterable: bool,
    max_height: u16,
) -> u16 {
    let content_rows = list_content_rows(count, detail_count, filterable);
    let pad_y = list_vertical_padding(content_rows, max_height);
    let height = content_rows
        .saturating_add(2)
        .saturating_add(pad_y.saturating_mul(2));
    if max_height > 0 {
        height.min(max_height)
    } else {
        height
    }
}

fn list_content_rows(count: usize, detail_count: usize, filterable: bool) -> u16 {
    let rows = u16::try_from(count)
        .unwrap_or(MAX_OVERLAY_ITEMS)
        .clamp(1, MAX_OVERLAY_ITEMS);
    let header_rows: u16 = if filterable { 2 } else { 0 };
    let detail_rows = if detail_count == 0 {
        0
    } else {
        u16::try_from(detail_count.min(MAX_OVERLAY_DETAIL_LINES) + 1).unwrap_or(u16::MAX)
    };
    header_rows.saturating_add(rows).saturating_add(detail_rows)
}

const fn list_vertical_padding(content_rows: u16, area_height: u16) -> u16 {
    if area_height >= content_rows.saturating_add(4) {
        LIST_VERTICAL_PADDING
    } else {
        0
    }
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
    extra_hint: Option<&str>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cancel_hint = chrome.dismiss.hint_label("cancel");
    let nav_hint = format!("{} select", nav_vertical_key(chrome.ascii));
    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if view.items.len() > 1 {
        parts.push(&nav_hint);
    }
    if !view.items.is_empty() {
        parts.push("Enter confirm");
    }
    if let Some(extra) = extra_hint {
        parts.push(extra);
    }
    parts.push(&cancel_hint);
    let hint = join_hints(&parts, chrome.ascii);
    let inner_width = usize::from(area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME));
    let details: Vec<Line<'static>> = view
        .details
        .iter()
        .take(MAX_OVERLAY_DETAIL_LINES)
        .map(|detail| {
            Line::from(Span::styled(
                truncate_to_width(detail, inner_width, chrome.ascii),
                ctx.theme.chrome.muted,
            ))
        })
        .collect();
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: &hint,
            query: view.query,
            cursor: view.cursor,
            empty_label: "(no matches)",
            selected: view.selected,
            items: view.items,
            details: &details,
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
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cancel_hint = chrome.dismiss.hint_label("cancel");
    let hint = join_hints(&["Enter confirm", &cancel_hint], chrome.ascii);
    let block_title = format_overlay_title(
        view.title,
        &hint,
        usize::from(area.width.saturating_sub(2)),
        chrome.ascii,
    );
    let block = overlay_block(block_title, ctx.theme.chrome.border_focused, chrome.ascii);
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
    let cancel_hint = chrome.dismiss.hint_label("cancel");
    let nav_hint = format!("{} select", nav_vertical_key(chrome.ascii));
    let selected_entry = view
        .items
        .get(view.selected.min(view.items.len().saturating_sub(1)))
        .copied();
    let enter_hint = selected_entry.map(|entry| match &entry.target {
        PaletteTarget::Prefill(_) => "Enter prefill",
        PaletteTarget::SlashCommand(_) | PaletteTarget::KeyAction(_) => "Enter run",
    });
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if view.items.len() > 1 {
        parts.push(&nav_hint);
    }
    if let Some(enter) = enter_hint {
        parts.push(enter);
    }
    parts.push(&cancel_hint);
    let hint = join_hints(&parts, chrome.ascii);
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
            render_two_column_rows(
                visible,
                |entry| TwoColumnRow {
                    name: &entry.name,
                    description: &entry.description,
                    tag: entry.shortcut.as_deref(),
                },
                local_selected,
                inner_width,
                gutter_width,
                ctx,
                chrome.ascii,
            )
        },
        frame,
        area,
        hits,
    );
}

pub(super) fn render_help_overlay(
    view: ListView<'_, &HelpEntry>,
    details: &[Line<'static>],
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let close_hint = chrome.dismiss.hint_label("close");
    let nav_hint = format!("{} select", nav_vertical_key(chrome.ascii));
    let selected_entry = view
        .items
        .get(view.selected.min(view.items.len().saturating_sub(1)))
        .copied();
    let enter_hint = selected_entry.and_then(|entry| match &entry.action {
        Some(HelpAction::RunCommand(_)) => Some("Enter run"),
        Some(HelpAction::Prefill(_)) => Some("Enter prefill"),
        None => None,
    });
    let mut parts: Vec<&str> = Vec::new();
    if view.items.len() > 1 {
        parts.push(&nav_hint);
    }
    if let Some(enter) = enter_hint {
        parts.push(enter);
    }
    parts.push(&close_hint);
    let hint = join_hints(&parts, chrome.ascii);

    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: &hint,
            query: view.query,
            cursor: view.cursor,
            empty_label: "(no matching help entries)",
            selected: view.selected,
            items: view.items,
            details,
            filterable: true,
            search_icon: chrome.search_icon,
            ascii: chrome.ascii,
        },
        ctx,
        |visible, local_selected, inner_width, gutter_width| {
            let source_labels: Vec<_> = visible.iter().map(|entry| entry.source.label()).collect();
            let paired: Vec<_> = visible.iter().zip(source_labels.iter()).collect();
            render_two_column_rows(
                &paired,
                |&(entry, label)| TwoColumnRow {
                    name: &entry.name,
                    description: &entry.description,
                    tag: Some(entry.shortcut.as_deref().unwrap_or(label.as_ref())),
                },
                local_selected,
                inner_width,
                gutter_width,
                ctx,
                chrome.ascii,
            )
        },
        frame,
        area,
        hits,
    );
}

pub(super) fn help_detail_lines(
    entry: &HelpEntry,
    inner_width: usize,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    if inner_width == 0 {
        return Vec::new();
    }
    let sep = if ascii { " | " } else { " · " };
    let mut raw_lines = Vec::new();

    let mut header_parts = Vec::new();
    if let Some(usage) = entry.usage.as_deref().filter(|u| !u.trim().is_empty()) {
        header_parts.push(format!("Usage: {} {}", entry.name, usage.trim()));
    } else {
        header_parts.push(entry.name.clone());
    }
    if !entry.aliases.is_empty() {
        header_parts.push(format!("Aliases: {}", entry.aliases.join(", ")));
    }
    if let Some(shortcut) = entry.shortcut.as_deref() {
        header_parts.push(format!("Keys: {shortcut}"));
    }
    header_parts.push(format!("Source: {}", entry.source.label()));
    raw_lines.push(Line::from(Span::styled(
        crate::sanitize_body_line(&header_parts.join(sep)).into_owned(),
        ctx.theme.overlay.item,
    )));

    if !entry.description.trim().is_empty() {
        raw_lines.push(Line::from(Span::styled(
            crate::sanitize_body_line(&entry.description).into_owned(),
            ctx.theme.chrome.muted,
        )));
    }

    for line in &entry.meta {
        if !line.trim().is_empty() {
            raw_lines.push(Line::from(Span::styled(
                crate::sanitize_body_line(line).into_owned(),
                ctx.theme.chrome.muted,
            )));
        }
    }

    let mut wrapped = wrap_lines(&raw_lines, inner_width);
    wrapped.truncate(MAX_OVERLAY_DETAIL_LINES);
    wrapped
}

#[derive(Clone, Copy)]
pub(super) struct TwoColumnRow<'a> {
    pub(super) name: &'a str,
    pub(super) description: &'a str,
    pub(super) tag: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(super) struct TwoColumnStyle {
    pub(super) name: Style,
    pub(super) detail: Style,
}

#[derive(Clone, Copy)]
pub(super) struct TwoColumnLayout {
    pub(super) name_col_width: usize,
    pub(super) inner_width: usize,
    pub(super) ascii: bool,
}

fn render_two_column_rows<T>(
    visible: &[T],
    project: impl Fn(&T) -> TwoColumnRow<'_>,
    local_selected: usize,
    inner_width: usize,
    gutter_width: usize,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let name_col_width = visible
        .iter()
        .map(|item| crate::sanitize_body_line(project(item).name).width())
        .max()
        .unwrap_or(0);
    let layout = TwoColumnLayout {
        name_col_width,
        inner_width,
        ascii,
    };
    visible
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let is_selected = offset == local_selected;
            let prefix = list_item_prefix(is_selected, gutter_width, ascii);
            let style = TwoColumnStyle {
                name: if is_selected {
                    ctx.theme.overlay.selected
                } else {
                    ctx.theme.overlay.item
                },
                detail: if is_selected {
                    ctx.theme.overlay.selected
                } else {
                    ctx.theme.chrome.muted
                },
            };
            fit_two_column_row(project(item), &prefix, layout, style)
        })
        .collect()
}

pub(super) fn fit_two_column_row(
    row: TwoColumnRow<'_>,
    prefix: &str,
    layout: TwoColumnLayout,
    style: TwoColumnStyle,
) -> Line<'static> {
    if layout.inner_width == 0 {
        return Line::default();
    }
    let prefix_w = prefix.width();
    if prefix_w >= layout.inner_width {
        return Line::from(Span::styled(
            truncate_to_width(prefix, layout.inner_width, layout.ascii),
            style.name,
        ));
    }

    let name = crate::sanitize_body_line(row.name);
    let description = crate::sanitize_body_line(row.description);
    let tag_text = row
        .tag
        .map(|s| format!("  [{}]", crate::sanitize_body_line(s)));
    let tag_w = tag_text.as_deref().map_or(0, str::width);
    let pad = " ".repeat(layout.name_col_width.saturating_sub(name.width()));

    if let Some(desc_budget) = layout
        .inner_width
        .checked_sub(prefix_w + layout.name_col_width + 2)
        && desc_budget > 0
    {
        let fits_tag = description.width() + tag_w <= desc_budget;
        let mut spans = vec![
            Span::styled(format!("{prefix}{name}{pad}"), style.name),
            Span::styled(
                format!(
                    "  {}",
                    truncate_to_width(&description, desc_budget, layout.ascii)
                ),
                style.detail,
            ),
        ];
        if fits_tag && let Some(tag) = tag_text {
            spans.push(Span::styled(tag, style.detail));
        }
        return Line::from(spans);
    }

    let name_budget = layout.inner_width - prefix_w;
    let name = truncate_to_width(&name, name_budget, layout.ascii);
    Line::from(Span::styled(format!("{prefix}{name}"), style.name))
}

struct SearchableListSpec<'a, T> {
    title: &'a str,
    hint: &'a str,
    query: &'a str,
    cursor: usize,
    empty_label: &'a str,
    selected: usize,
    items: &'a [T],
    details: &'a [Line<'static>],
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
    let total_items = spec.items.len();
    let content_rows = list_content_rows(total_items, spec.details.len(), spec.filterable);
    let pad_y = list_vertical_padding(content_rows, area.height);
    let inner_rows = usize::from(area.height.saturating_sub(2 + pad_y * 2));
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
    let item_rows = inner_rows.saturating_sub(header_rows);
    let max_visible = usize::from(MAX_OVERLAY_ITEMS).min(item_rows.max(1));
    let clamped_selected = spec.selected.min(total_items.saturating_sub(1));
    let range = if total_items == 0 || item_rows == 0 {
        0..0
    } else {
        visible_window(total_items, clamped_selected, max_visible)
    };
    let border_budget = usize::from(area.width.saturating_sub(2));
    let title = format_overlay_title(spec.title, "", border_budget, spec.ascii);
    let indicator =
        list_position_indicator(clamped_selected, range.clone(), total_items, spec.ascii);
    let block = apply_overlay_footer(
        overlay_block_padded(title, ctx.theme.chrome.border_focused, spec.ascii, pad_y),
        spec.hint,
        indicator.as_deref(),
        border_budget,
        ctx.theme.chrome.muted,
        ctx.theme.chrome.muted,
        spec.ascii,
    );
    let inner = block.inner(area);
    hits.push_selectable(inner);
    if spec.items.is_empty() {
        if item_rows > 0 {
            lines.push(Line::from(Span::styled(
                truncate_to_width(spec.empty_label, inner_width, spec.ascii),
                ctx.theme.chrome.muted,
            )));
        }
    } else if !range.is_empty() {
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
    let available_detail_rows = usize::from(inner.height)
        .saturating_sub(lines.len() + 1)
        .min(MAX_OVERLAY_DETAIL_LINES);
    if !spec.details.is_empty() && inner_width > 0 && available_detail_rows > 0 {
        let rule = if spec.ascii { "-" } else { "─" };
        lines.push(Line::from(Span::styled(
            rule.repeat(inner_width),
            ctx.theme.chrome.border,
        )));
        lines.extend(spec.details.iter().take(available_detail_rows).cloned());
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
