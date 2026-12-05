//! Inline overlay and command palette rendering.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use crate::input::overlay::{Overlay, PaletteEntry};
use crate::style::theme::RenderCtx;

use super::{ASCII_BORDER_SET, visible_window};

/// Maximum visible rows inside a select overlay.
const MAX_OVERLAY_ITEMS: u16 = 6;

pub(super) fn overlay_height(overlay: &Overlay) -> u16 {
    match overlay {
        Overlay::Select { .. } => {
            let count = u16::try_from(overlay.filtered_items().len())
                .unwrap_or(MAX_OVERLAY_ITEMS)
                .clamp(1, MAX_OVERLAY_ITEMS);
            // Borders (2) + filter line (1) + items
            count.saturating_add(3)
        }

        Overlay::Confirm { .. } => 5,

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => {
            let count = u16::try_from(overlay.filtered_palette_entries().len())
                .unwrap_or(MAX_OVERLAY_ITEMS)
                .clamp(1, MAX_OVERLAY_ITEMS);
            // Borders (2) + search line (1) + divider (1) + entries
            count.saturating_add(4)
        }
    }
}

fn overlay_block<'a>(title: String, border_style: Style, ascii: bool) -> Block<'a> {
    let block = Block::bordered()
        .title(title)
        .border_style(border_style)
        .padding(Padding::horizontal(1));
    if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else {
        block.border_type(BorderType::Rounded)
    }
}

pub(super) fn render_overlay(
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    search_icon: &str,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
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
            render_select_overlay(view, ctx, ascii, frame, area);
        }

        Overlay::Confirm {
            title,
            message,
            selected,
        } => {
            render_confirm_overlay(title, message, *selected, ctx, ascii, frame, area);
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
            render_palette_overlay(view, ctx, search_icon, ascii, frame, area);
        }
    }
}

fn render_input_overlay(
    title: &str,
    value: &str,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let widget = Paragraph::new(value).block(overlay_block(
        format!(" {title} (Enter confirm, Esc cancel) "),
        ctx.theme.chrome.border_focused,
        ascii,
    ));
    frame.render_widget(widget, area);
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
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let mut lines = vec![Line::from(Span::styled(
        format!("filter: {}", view.filter),
        ctx.theme.chrome.muted,
    ))];
    if view.items.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no matches)",
            ctx.theme.chrome.muted,
        )));
    } else {
        let max_visible = usize::from(MAX_OVERLAY_ITEMS);
        let clamped_selected = view.selected.min(view.items.len().saturating_sub(1));
        let range = visible_window(view.items.len(), clamped_selected, max_visible);
        let start = range.start;
        for (offset, item) in view.items[range].iter().enumerate() {
            let is_selected = start + offset == clamped_selected;
            let prefix = if is_selected { "> " } else { "  " };
            let style = if is_selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.overlay.item
            };
            lines.push(Line::from(Span::styled(format!("{prefix}{item}"), style)));
        }
    }
    let widget = Paragraph::new(lines).block(overlay_block(
        format!(" {} (Enter select, Esc cancel) ", view.title),
        ctx.theme.chrome.border_focused,
        ascii,
    ));
    frame.render_widget(widget, area);
}

fn render_confirm_overlay(
    title: &str,
    message: &str,
    selected: bool,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let yes_style = if selected {
        ctx.theme.overlay.selected
    } else {
        ctx.theme.overlay.item
    };
    let no_style = if selected {
        ctx.theme.overlay.item
    } else {
        ctx.theme.overlay.selected
    };
    let lines = vec![
        Line::from(Span::styled(message.to_owned(), ctx.theme.overlay.title)),
        Line::default(),
        Line::from(vec![
            Span::styled(" [Yes] ", yes_style),
            Span::raw("  "),
            Span::styled(" [No] ", no_style),
        ]),
    ];
    let widget = Paragraph::new(lines).block(overlay_block(
        format!(" {title} (y/n, Esc cancel) "),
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
) {
    let query_span = if palette.query.is_empty() {
        Span::styled("Type to filter...", ctx.theme.chrome.muted)
    } else {
        Span::styled(palette.query.to_owned(), ctx.theme.overlay.item)
    };
    let divider_ch = if ascii { "-" } else { "─" };
    let divider = divider_ch.repeat(usize::from(area.width.saturating_sub(4)));

    let mut lines = vec![
        Line::from(vec![
            Span::styled(format!("{search_icon} "), ctx.theme.chrome.border_focused),
            query_span,
        ]),
        Line::from(Span::styled(divider, ctx.theme.chrome.border)),
    ];
    if palette.entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no matching commands)",
            ctx.theme.chrome.muted,
        )));
    } else {
        let max_visible = usize::from(MAX_OVERLAY_ITEMS);
        let clamped_selected = palette
            .selected
            .min(palette.entries.len().saturating_sub(1));
        let range = visible_window(palette.entries.len(), clamped_selected, max_visible);
        let start = range.start;
        let visible = &palette.entries[range];
        let name_col_width = visible
            .iter()
            .map(|entry| entry.name.width())
            .max()
            .unwrap_or(0);
        for (offset, entry) in visible.iter().enumerate() {
            let is_selected = start + offset == clamped_selected;
            let prefix = if is_selected { "> " } else { "  " };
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
            let pad = " ".repeat(name_col_width.saturating_sub(entry.name.width()));
            let mut spans = vec![
                Span::styled(format!("{prefix}{}{pad}", entry.name), name_style),
                Span::styled(format!("  {}", entry.description), detail_style),
            ];
            if let Some(shortcut) = &entry.shortcut {
                spans.push(Span::styled(format!("  [{shortcut}]"), detail_style));
            }
            lines.push(Line::from(spans));
        }
    }
    let widget = Paragraph::new(lines).block(overlay_block(
        format!(" {} (Enter run, Esc cancel) ", palette.title),
        ctx.theme.chrome.border_focused,
        ascii,
    ));
    frame.render_widget(widget, area);
}
