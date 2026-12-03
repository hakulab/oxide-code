//! Inline overlay and command palette rendering.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};

use crate::input::overlay::{Overlay, PaletteEntry};
use crate::style::theme::RenderCtx;

use super::ASCII_BORDER_SET;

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

        Overlay::Confirm { .. } => 4,

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => {
            let count = u16::try_from(overlay.filtered_palette_entries().len())
                .unwrap_or(MAX_OVERLAY_ITEMS)
                .clamp(1, MAX_OVERLAY_ITEMS);
            // Borders (2) + search line (1) + entries
            count.saturating_add(3)
        }
    }
}

fn overlay_block<'a>(title: String, border_style: Style, ascii: bool) -> Block<'a> {
    let block = Block::bordered().title(title).border_style(border_style);
    if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else {
        block.border_type(BorderType::Rounded)
    }
}

pub(super) fn render_overlay(
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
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
            let mut lines = vec![Line::from(Span::styled(
                format!("filter: {filter}"),
                ctx.theme.chrome.muted,
            ))];
            let items = overlay.filtered_items();
            if items.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no matches)",
                    ctx.theme.chrome.muted,
                )));
            } else {
                let max_visible = usize::from(MAX_OVERLAY_ITEMS);
                let clamped_selected = (*selected).min(items.len().saturating_sub(1));
                let window_start = if clamped_selected >= max_visible {
                    clamped_selected + 1 - max_visible
                } else {
                    0
                };
                for (idx, item) in items
                    .iter()
                    .enumerate()
                    .skip(window_start)
                    .take(max_visible)
                {
                    let is_selected = idx == clamped_selected;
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
                format!(" {title} (Enter select, Esc cancel) "),
                ctx.theme.chrome.border_focused,
                ascii,
            ));
            frame.render_widget(widget, area);
        }

        Overlay::Confirm {
            title,
            message,
            selected,
        } => {
            let yes_style = if *selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.overlay.item
            };
            let no_style = if *selected {
                ctx.theme.overlay.item
            } else {
                ctx.theme.overlay.selected
            };
            let lines = vec![
                Line::from(Span::styled(message.clone(), ctx.theme.overlay.title)),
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

        Overlay::Input { title, value, .. } => {
            let widget = Paragraph::new(value.as_str()).block(overlay_block(
                format!(" {title} (Enter confirm, Esc cancel) "),
                ctx.theme.chrome.border_focused,
                ascii,
            ));
            frame.render_widget(widget, area);
        }

        Overlay::Palette {
            title,
            selected,
            query,
            ..
        } => {
            let entries = overlay.filtered_palette_entries();
            let view = PaletteView::new(title, *selected, query, &entries);
            render_palette_overlay(view, ctx, ascii, frame, area);
        }
    }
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
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let mut lines = vec![Line::from(Span::styled(
        format!("search: {}", palette.query),
        ctx.theme.chrome.muted,
    ))];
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
        let window_start = if clamped_selected >= max_visible {
            clamped_selected + 1 - max_visible
        } else {
            0
        };
        for (idx, entry) in palette
            .entries
            .iter()
            .enumerate()
            .skip(window_start)
            .take(max_visible)
        {
            let is_selected = idx == clamped_selected;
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
            let mut spans = vec![
                Span::styled(format!("{prefix}{}", entry.name), name_style),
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
