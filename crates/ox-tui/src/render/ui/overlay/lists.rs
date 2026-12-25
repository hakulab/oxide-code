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
use crate::input::overlay::{HelpAction, HelpEntry, PaletteEntry};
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

const fn list_vertical_padding(content_rows: u16, area_height: u16) -> u16 {
    if area_height >= content_rows.saturating_add(4) {
        LIST_VERTICAL_PADDING
    } else {
        0
    }
}

pub(super) fn searchable_list_height(
    count: usize,
    detail_count: usize,
    filterable: bool,
    max_height: u16,
) -> u16 {
    let rows = u16::try_from(count)
        .unwrap_or(MAX_OVERLAY_ITEMS)
        .clamp(1, MAX_OVERLAY_ITEMS);
    let header_rows: u16 = if filterable { 2 } else { 0 };
    let detail_rows = if detail_count == 0 {
        0
    } else {
        u16::try_from(detail_count.min(MAX_OVERLAY_DETAIL_LINES) + 1).unwrap_or(u16::MAX)
    };
    let content_rows = header_rows.saturating_add(rows).saturating_add(detail_rows);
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
    let cancel_hint = chrome.dismiss.hint_label("cancel");
    let nav_hint = format!("{} select", nav_vertical_key(chrome.ascii));
    let hint = if view.items.len() > 1 {
        join_hints(&[&nav_hint, "Enter confirm", &cancel_hint], chrome.ascii)
    } else {
        join_hints(&["Enter confirm", &cancel_hint], chrome.ascii)
    };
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
    let hint = if view.items.len() > 1 {
        join_hints(&[&nav_hint, "Enter run", &cancel_hint], chrome.ascii)
    } else {
        join_hints(&["Enter run", &cancel_hint], chrome.ascii)
    };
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

pub(super) fn render_help_overlay(
    view: ListView<'_, &HelpEntry>,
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
    let inner_width = usize::from(area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME));
    let details = selected_entry
        .map(|entry| help_detail_lines(entry, inner_width, ctx, chrome.ascii))
        .unwrap_or_default();

    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: &hint,
            query: view.query,
            cursor: view.cursor,
            empty_label: "(no matching help entries)",
            selected: view.selected,
            items: view.items,
            details: &details,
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
                    let tag = entry.shortcut.as_deref().unwrap_or(&entry.source);
                    fit_two_column_row(
                        &entry.name,
                        &entry.description,
                        Some(tag),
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
    header_parts.push(format!("Source: {}", entry.source));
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

pub(super) fn fit_palette_row(
    entry: &PaletteEntry,
    prefix: &str,
    name_col_width: usize,
    inner_width: usize,
    name_style: Style,
    detail_style: Style,
    ascii: bool,
) -> Line<'static> {
    fit_two_column_row(
        &entry.name,
        &entry.description,
        entry.shortcut.as_deref(),
        prefix,
        name_col_width,
        inner_width,
        name_style,
        detail_style,
        ascii,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared row formatter keeps palette and help columns aligned without intermediate wrapper allocations"
)]
fn fit_two_column_row(
    raw_name: &str,
    raw_description: &str,
    raw_tag: Option<&str>,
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

    let name = crate::sanitize_body_line(raw_name);
    let description = crate::sanitize_body_line(raw_description);
    let tag_text = raw_tag.map(|s| format!("  [{}]", crate::sanitize_body_line(s)));
    let tag_w = tag_text.as_deref().map_or(0, str::width);
    let pad = " ".repeat(name_col_width.saturating_sub(name.width()));

    if let Some(desc_budget) = inner_width.checked_sub(prefix_w + name_col_width + 2)
        && desc_budget > 0
    {
        let fits_tag = description.width() + tag_w <= desc_budget;
        let mut spans = vec![
            Span::styled(format!("{prefix}{name}{pad}"), name_style),
            Span::styled(
                format!("  {}", truncate_to_width(&description, desc_budget, ascii)),
                detail_style,
            ),
        ];
        if fits_tag && let Some(tag) = tag_text {
            spans.push(Span::styled(tag, detail_style));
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
    let max_visible = usize::from(MAX_OVERLAY_ITEMS);
    let clamped_selected = spec.selected.min(total_items.saturating_sub(1));
    let range = if total_items == 0 {
        0..0
    } else {
        visible_window(total_items, clamped_selected, max_visible)
    };
    let header_count: usize = if spec.filterable { 2 } else { 0 };
    let visible_item_rows = total_items.clamp(1, max_visible);
    let detail_count = spec.details.len().min(MAX_OVERLAY_DETAIL_LINES);
    let detail_section_rows = if detail_count == 0 {
        0
    } else {
        detail_count + 1
    };
    let content_rows =
        u16::try_from(header_count + visible_item_rows + detail_section_rows).unwrap_or(u16::MAX);
    let pad_y = list_vertical_padding(content_rows, area.height);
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
        spec.ascii,
    );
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
