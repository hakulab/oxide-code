//! Inline overlay and command palette rendering.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::{bordered_block, list_item_prefix, search_icon_prefix, visible_window};
use crate::input::overlay::{Overlay, PaletteEntry};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{clamp_wrapped_lines, truncate_to_width, wrap_lines};
use crate::style::theme::RenderCtx;

/// Maximum visible rows inside a select overlay.
const MAX_OVERLAY_ITEMS: u16 = 6;

/// Maximum visible wrapped message rows inside a confirm overlay.
const MAX_CONFIRM_MESSAGE_LINES: usize = 4;

const OVERLAY_HORIZONTAL_PADDING: u16 = 1;

/// Total horizontal columns occupied by overlay borders (2) plus left / right padding.
const OVERLAY_HORIZONTAL_CHROME: u16 = 2 + OVERLAY_HORIZONTAL_PADDING * 2;

/// Placeholder displayed inside empty overlay search bars.
const SEARCH_PLACEHOLDER: &str = "Type to filter...";

pub(super) fn overlay_height(overlay: &Overlay, ctx: RenderCtx<'_>, ascii: bool) -> u16 {
    match overlay {
        Overlay::Select { .. } => searchable_list_height(overlay.filtered_items().len()),

        Overlay::Confirm { message, .. } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let message_rows =
                u16::try_from(confirm_message_lines(message, content_width, ctx, ascii).len())
                    .unwrap_or(u16::MAX);
            // Borders (2) + message lines + blank separator (1) + buttons (1)
            message_rows.saturating_add(4)
        }

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => searchable_list_height(overlay.filtered_palette_entries().len()),
    }
}

fn searchable_list_height(count: usize) -> u16 {
    let rows = u16::try_from(count)
        .unwrap_or(MAX_OVERLAY_ITEMS)
        .clamp(1, MAX_OVERLAY_ITEMS);
    // Borders (2) + search line (1) + divider (1) + items
    rows.saturating_add(4)
}

pub(super) fn render_overlay(
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    search_icon: &str,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::OverlaySurface);
    match overlay {
        Overlay::Select {
            title,
            selected,
            filter,
            ..
        } => {
            let items = overlay.filtered_items();
            let view = SelectView {
                title,
                selected: *selected,
                filter,
                items: &items,
            };
            render_select_overlay(view, ctx, search_icon, ascii, frame, area, hits);
        }

        Overlay::Confirm {
            title,
            message,
            selected,
        } => {
            let view = ConfirmView {
                title,
                message,
                selected: *selected,
            };
            render_confirm_overlay(view, ctx, ascii, frame, area, hits);
        }

        Overlay::Input { title, value, .. } => {
            render_input_overlay(title, value, ctx, ascii, frame, area);
        }

        Overlay::Palette {
            title,
            selected,
            query,
            ..
        } => {
            let entries = overlay.filtered_palette_entries();
            let view = PaletteView::new(title, *selected, query, &entries);
            render_palette_overlay(view, ctx, search_icon, ascii, frame, area, hits);
        }
    }
}

fn confirm_message_lines(
    message: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let width_opt = (content_width > 0).then_some(content_width);
    let md_opts = MarkdownOptions::new(ctx.theme)
        .base_style(ctx.theme.overlay.title)
        .width(width_opt)
        .ascii(ascii);
    let rendered = render_markdown(message, &md_opts);
    let mut wrapped = wrap_lines(&rendered, usize::from(content_width));
    if wrapped.is_empty() {
        return vec![Line::default()];
    }
    clamp_wrapped_lines(
        &mut wrapped,
        MAX_CONFIRM_MESSAGE_LINES,
        usize::from(content_width),
        ctx.theme.overlay.title,
        ascii,
    );
    wrapped
}

#[derive(Clone, Copy)]
struct SelectView<'a> {
    title: &'a str,
    selected: usize,
    filter: &'a str,
    items: &'a [&'a str],
}

fn render_select_overlay(
    view: SelectView<'_>,
    ctx: RenderCtx<'_>,
    search_icon: &str,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: "Enter select, Esc cancel",
            query: view.filter,
            empty_label: "(no matches)",
            selected: view.selected,
            items: view.items,
            search_icon,
            ascii,
        },
        ctx,
        frame,
        area,
        hits,
        HitTarget::SelectRow,
        |visible, local_selected, inner_width, gutter_width| {
            visible
                .iter()
                .enumerate()
                .map(|(offset, item)| {
                    let is_selected = offset == local_selected;
                    let prefix = list_item_prefix(is_selected, gutter_width);
                    let prefix_w = prefix.width();
                    let style = if is_selected {
                        ctx.theme.overlay.selected
                    } else {
                        ctx.theme.overlay.item
                    };
                    let row_text = if inner_width > prefix_w {
                        format!(
                            "{prefix}{}",
                            truncate_to_width(item, inner_width - prefix_w, ascii)
                        )
                    } else {
                        truncate_to_width(&prefix, inner_width, ascii)
                    };
                    Line::from(Span::styled(row_text, style))
                })
                .collect()
        },
    );
}

#[derive(Clone, Copy)]
struct ConfirmView<'a> {
    title: &'a str,
    message: &'a str,
    selected: bool,
}

fn render_confirm_overlay(
    view: ConfirmView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let block_title = format_overlay_title(
        view.title,
        "y/n, Esc cancel",
        usize::from(area.width.saturating_sub(2)),
        ascii,
    );
    let block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    let inner = block.inner(area);

    let yes_style = if view.selected {
        ctx.theme.overlay.selected
    } else {
        ctx.theme.overlay.item
    };
    let no_style = if view.selected {
        ctx.theme.overlay.item
    } else {
        ctx.theme.overlay.selected
    };
    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let mut lines = confirm_message_lines(view.message, content_width, ctx, ascii);
    lines.push(Line::default());
    let button_row_offset = lines.len();
    let yes_label = " [Yes] ";
    let gap = "  ";
    let no_label = " [No] ";
    lines.push(Line::from(vec![
        Span::styled(yes_label, yes_style),
        Span::raw(gap),
        Span::styled(no_label, no_style),
    ]));

    if button_row_offset < usize::from(inner.height) {
        let y = inner
            .y
            .saturating_add(u16::try_from(button_row_offset).unwrap_or(u16::MAX));
        let yes_w = u16::try_from(yes_label.width()).unwrap_or(u16::MAX);
        let gap_w = u16::try_from(gap.width()).unwrap_or(u16::MAX);
        let no_w = u16::try_from(no_label.width()).unwrap_or(u16::MAX);
        let yes_rect = Rect::new(inner.x, y, yes_w, 1).intersection(inner);
        let no_rect = Rect::new(
            inner.x.saturating_add(yes_w).saturating_add(gap_w),
            y,
            no_w,
            1,
        )
        .intersection(inner);
        hits.push(yes_rect, HitTarget::ConfirmButton(true));
        hits.push(no_rect, HitTarget::ConfirmButton(false));
    }

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

fn render_input_overlay(
    title: &str,
    value: &str,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let inner_width = usize::from(area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME));
    let block_title = format_overlay_title(
        title,
        "Enter confirm, Esc cancel",
        usize::from(area.width.saturating_sub(2)),
        ascii,
    );
    let widget = Paragraph::new(truncate_to_width(value, inner_width, ascii)).block(overlay_block(
        block_title,
        ctx.theme.chrome.border_focused,
        ascii,
    ));
    frame.render_widget(widget, area);
}

#[derive(Clone, Copy)]
struct PaletteView<'a> {
    title: &'a str,
    selected: usize,
    query: &'a str,
    entries: &'a [&'a PaletteEntry],
}

impl<'a> PaletteView<'a> {
    const fn new(
        title: &'a str,
        selected: usize,
        query: &'a str,
        entries: &'a [&'a PaletteEntry],
    ) -> Self {
        Self {
            title,
            selected,
            query,
            entries,
        }
    }
}

fn render_palette_overlay(
    palette: PaletteView<'_>,
    ctx: RenderCtx<'_>,
    search_icon: &str,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: palette.title,
            hint: "Enter run, Esc cancel",
            query: palette.query,
            empty_label: "(no matching commands)",
            selected: palette.selected,
            items: palette.entries,
            search_icon,
            ascii,
        },
        ctx,
        frame,
        area,
        hits,
        HitTarget::PaletteRow,
        |visible, local_selected, inner_width, gutter_width| {
            let name_col_width = visible
                .iter()
                .map(|entry| entry.name.width())
                .max()
                .unwrap_or(0);
            visible
                .iter()
                .enumerate()
                .map(|(offset, entry)| {
                    let is_selected = offset == local_selected;
                    let prefix = list_item_prefix(is_selected, gutter_width);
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
                        ascii,
                    )
                })
                .collect()
        },
    );
}

fn fit_palette_row(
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

    let shortcut_text = entry.shortcut.as_ref().map(|s| format!("  [{s}]"));
    let shortcut_w = shortcut_text.as_deref().map_or(0, UnicodeWidthStr::width);
    let full_width = prefix_w + name_col_width + 2 + entry.description.width() + shortcut_w;
    let pad = " ".repeat(name_col_width.saturating_sub(entry.name.width()));

    if full_width <= inner_width {
        let mut spans = vec![
            Span::styled(format!("{prefix}{}{pad}", entry.name), name_style),
            Span::styled(format!("  {}", entry.description), detail_style),
        ];
        if let Some(shortcut) = shortcut_text {
            spans.push(Span::styled(shortcut, detail_style));
        }
        return Line::from(spans);
    }

    if let Some(desc_budget) = inner_width.checked_sub(prefix_w + name_col_width + 2)
        && desc_budget > 0
    {
        return Line::from(vec![
            Span::styled(format!("{prefix}{}{pad}", entry.name), name_style),
            Span::styled(
                format!(
                    "  {}",
                    truncate_to_width(&entry.description, desc_budget, ascii)
                ),
                detail_style,
            ),
        ]);
    }

    let name_budget = inner_width - prefix_w;
    let name = truncate_to_width(&entry.name, name_budget, ascii);
    Line::from(Span::styled(format!("{prefix}{name}"), name_style))
}

struct SearchableListSpec<'a, T> {
    title: &'a str,
    hint: &'a str,
    query: &'a str,
    empty_label: &'a str,
    selected: usize,
    items: &'a [T],
    search_icon: &'a str,
    ascii: bool,
}

fn render_searchable_list_overlay<T>(
    spec: &SearchableListSpec<'_, T>,
    ctx: RenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
    hit_target: impl Fn(usize) -> HitTarget,
    render_rows: impl FnOnce(&[T], usize, usize, usize) -> Vec<Line<'static>>,
) {
    let title = format_overlay_title(
        spec.title,
        spec.hint,
        usize::from(area.width.saturating_sub(2)),
        spec.ascii,
    );
    let block = overlay_block(title, ctx.theme.chrome.border_focused, spec.ascii);
    let inner = block.inner(area);
    let inner_width = usize::from(area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME));
    let mut lines = search_bar_lines(
        spec.query,
        SEARCH_PLACEHOLDER,
        inner_width,
        ctx,
        spec.search_icon,
        spec.ascii,
    );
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
        let gutter_width = search_icon_prefix(spec.search_icon).width();
        lines.extend(render_rows(
            visible,
            clamped_selected - start,
            inner_width,
            gutter_width,
        ));
        for offset in 0..visible.len() {
            let row_offset = header_rows + offset;
            if row_offset < usize::from(inner.height) {
                let y = inner
                    .y
                    .saturating_add(u16::try_from(row_offset).unwrap_or(u16::MAX));
                hits.push(
                    Rect::new(inner.x, y, inner.width, 1),
                    hit_target(start + offset),
                );
            }
        }
    }
    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

fn search_bar_lines(
    query: &str,
    placeholder: &str,
    inner_width: usize,
    ctx: RenderCtx<'_>,
    search_icon: &str,
    ascii: bool,
) -> Vec<Line<'static>> {
    let icon_prefix = search_icon_prefix(search_icon);
    let query_budget = inner_width.saturating_sub(icon_prefix.width());
    let query_span = if query.is_empty() {
        Span::styled(
            truncate_to_width(placeholder, query_budget, ascii),
            ctx.theme.chrome.muted,
        )
    } else {
        Span::styled(
            truncate_to_width(query, query_budget, ascii),
            ctx.theme.overlay.item,
        )
    };
    let divider_ch = if ascii { "-" } else { "─" };
    let divider = divider_ch.repeat(inner_width);

    vec![
        Line::from(vec![
            Span::styled(icon_prefix, ctx.theme.chrome.border_focused),
            query_span,
        ]),
        Line::from(Span::styled(divider, ctx.theme.chrome.border)),
    ]
}

fn format_overlay_title(title: &str, hint: &str, max_width: usize, ascii: bool) -> String {
    let full = format!(" {title} ({hint}) ");
    if full.width() <= max_width {
        return full;
    }
    let compact = format!(" {title} ");
    if compact.width() <= max_width {
        return compact;
    }
    if max_width >= 3 {
        format!(" {} ", truncate_to_width(title, max_width - 2, ascii))
    } else {
        truncate_to_width(title, max_width, ascii)
    }
}

fn overlay_block<'a>(title: String, border_style: Style, ascii: bool) -> Block<'a> {
    bordered_block(
        Borders::ALL,
        true,
        border_style,
        ascii,
        OVERLAY_HORIZONTAL_PADDING,
    )
    .title(title)
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;
    use unicode_width::UnicodeWidthStr as _;

    use super::fit_palette_row;
    use crate::input::overlay::{PaletteEntry, PaletteTarget};
    use crate::test_support::line_text;

    #[test]
    fn fit_palette_row_hides_shortcut_then_description_then_truncates_name() {
        let entry = PaletteEntry {
            name: "/clear".into(),
            description: "Clear transcript".into(),
            shortcut: Some("Ctrl+L".into()),
            target: PaletteTarget::SlashCommand("clear".into()),
        };
        let render = |width: usize| -> String {
            let line = fit_palette_row(
                &entry,
                ">  ",
                12,
                width,
                Style::default(),
                Style::default(),
                false,
            );
            let text = line_text(&line);
            assert!(
                text.width() <= width,
                "width={width} exceeded by {text:?} (w={})",
                text.width()
            );
            text
        };

        // Full row: ">  /clear        Clear transcript  [Ctrl+L]" = 3 + 12 + 2 + 16 + 10 = 43.
        assert_eq!(render(43), ">  /clear        Clear transcript  [Ctrl+L]");
        // Drops [shortcut], keeps aligned name column and full description.
        assert_eq!(render(42), ">  /clear        Clear transcript");
        // Truncates description while preserving name column alignment.
        assert_eq!(render(25), ">  /clear        Clear t…");
        // Drops description when name column leaves no room for it (3 + 12 + 2 = 17).
        assert_eq!(render(17), ">  /clear");
        // Keeps full name when name alone fits in inner_width - prefix_w.
        assert_eq!(render(9), ">  /clear");
        // Truncates name when name alone overflows inner_width - prefix_w.
        assert_eq!(render(7), ">  /cl…");
        // Prefix-only guard and zero width
        assert_eq!(render(3), ">  ");
        assert_eq!(render(2), ">…");
        assert_eq!(render(0), "");
    }
}
