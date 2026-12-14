//! Inline overlay and command palette rendering.

use std::cell::Cell;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::{bordered_block, list_item_prefix, search_icon_prefix, visible_window};
use crate::input::overlay::{Overlay, PaletteEntry, PermissionChoice};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{clamp_wrapped_lines, truncate_to_width, wrap_lines};
use crate::style::theme::RenderCtx;

/// Maximum visible rows inside a select overlay.
const MAX_OVERLAY_ITEMS: u16 = 6;

/// Maximum visible wrapped message rows inside a confirm overlay.
const MAX_CONFIRM_MESSAGE_LINES: usize = 4;

/// Minimum visible wrapped body rows inside an info overlay when the viewport is short.
const MIN_INFO_BODY_LINES: u16 = 4;

const OVERLAY_HORIZONTAL_PADDING: u16 = 1;

/// Total horizontal columns occupied by overlay borders (2) plus left / right padding.
const OVERLAY_HORIZONTAL_CHROME: u16 = 2 + OVERLAY_HORIZONTAL_PADDING * 2;

/// Placeholder displayed inside empty overlay search bars.
const SEARCH_PLACEHOLDER: &str = "Type to filter...";

pub(super) fn overlay_height(
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    viewport_height: u16,
    ascii: bool,
) -> u16 {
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

        Overlay::Permission { message, .. } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let message_rows =
                u16::try_from(confirm_message_lines(message, content_width, ctx, ascii).len())
                    .unwrap_or(u16::MAX);
            let button_rows =
                u16::try_from(permission_button_rows(content_width).len()).unwrap_or(1);
            // Borders (2) + message lines + blank separator (1) + button rows
            message_rows.saturating_add(3).saturating_add(button_rows)
        }

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => searchable_list_height(overlay.filtered_palette_entries().len()),

        Overlay::Info {
            body, streaming, ..
        } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let max_body = viewport_height.saturating_sub(10).max(MIN_INFO_BODY_LINES);
            let body_rows = u16::try_from(
                info_body_lines(body, *streaming, "", content_width, ctx, ascii).len(),
            )
            .unwrap_or(max_body)
            .clamp(1, max_body);
            // Borders (2) + body lines
            body_rows.saturating_add(2)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct OverlayChrome<'a> {
    pub(super) search_icon: &'a str,
    pub(super) spinner: &'a str,
    pub(super) ascii: bool,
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
    chrome: OverlayChrome<'_>,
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
            render_select_overlay(
                view,
                ctx,
                chrome.search_icon,
                chrome.ascii,
                frame,
                area,
                hits,
            );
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
            render_confirm_overlay(view, ctx, chrome.ascii, frame, area, hits);
        }

        Overlay::Permission {
            title,
            message,
            selected,
        } => {
            let view = PermissionView {
                title,
                message,
                selected: *selected,
            };
            render_permission_overlay(view, ctx, chrome.ascii, frame, area, hits);
        }

        Overlay::Input { title, value, .. } => {
            render_input_overlay(title, value, ctx, chrome.ascii, frame, area);
        }

        Overlay::Palette {
            title,
            selected,
            query,
            ..
        } => {
            let entries = overlay.filtered_palette_entries();
            let view = PaletteView::new(title, *selected, query, &entries);
            render_palette_overlay(
                view,
                ctx,
                chrome.search_icon,
                chrome.ascii,
                frame,
                area,
                hits,
            );
        }

        Overlay::Info {
            title,
            body,
            streaming,
            scroll,
        } => {
            let view = InfoView {
                title,
                body,
                streaming: *streaming,
                scroll,
                spinner: chrome.spinner,
            };
            render_info_overlay(view, ctx, chrome.ascii, frame, area);
        }
    }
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

    let yes_w = yes_label.width();
    hits.push_row_span(
        inner,
        button_row_offset,
        0,
        yes_w,
        HitTarget::ConfirmButton(true),
    );
    hits.push_row_span(
        inner,
        button_row_offset,
        yes_w + gap.width(),
        no_label.width(),
        HitTarget::ConfirmButton(false),
    );

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

#[derive(Clone, Copy)]
struct PermissionView<'a> {
    title: &'a str,
    message: &'a str,
    selected: PermissionChoice,
}

const PERMISSION_BUTTONS: [(PermissionChoice, &str); 4] = [
    (PermissionChoice::AllowOnce, " [y] Allow once "),
    (PermissionChoice::AllowSession, " [s] Session "),
    (PermissionChoice::AllowProject, " [p] Project "),
    (PermissionChoice::Deny, " [n] Deny "),
];

const PERMISSION_BUTTON_GAP: &str = "  ";

fn permission_button_rows(content_width: u16) -> Vec<Vec<(PermissionChoice, &'static str)>> {
    let max_width = usize::from(content_width);
    let gap_width = PERMISSION_BUTTON_GAP.width();
    let mut rows: Vec<Vec<(PermissionChoice, &'static str)>> = Vec::new();
    let mut current_row: Vec<(PermissionChoice, &'static str)> = Vec::new();
    let mut current_width = 0usize;

    for &(choice, label) in &PERMISSION_BUTTONS {
        let label_width = label.width();
        let added = if current_row.is_empty() {
            label_width
        } else {
            gap_width + label_width
        };
        if !current_row.is_empty() && current_width + added > max_width {
            rows.push(current_row);
            current_row = vec![(choice, label)];
            current_width = label_width;
        } else {
            current_row.push((choice, label));
            current_width += added;
        }
    }
    if !current_row.is_empty() {
        rows.push(current_row);
    }
    rows
}

fn render_permission_overlay(
    view: PermissionView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let block_title = format_overlay_title(
        view.title,
        "y/s/p/n, Esc cancel",
        usize::from(area.width.saturating_sub(2)),
        ascii,
    );
    let block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    let inner = block.inner(area);

    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let mut lines = confirm_message_lines(view.message, content_width, ctx, ascii);
    lines.push(Line::default());

    let gap_width = PERMISSION_BUTTON_GAP.width();
    for row in permission_button_rows(content_width) {
        let row_offset = lines.len();
        let mut spans = Vec::new();
        let mut col_offset = 0usize;
        for (idx, (choice, label)) in row.into_iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw(PERMISSION_BUTTON_GAP));
                col_offset += gap_width;
            }
            let style = if view.selected == choice {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.overlay.item
            };
            let label_width = label.width();
            spans.push(Span::styled(label, style));
            hits.push_row_span(
                inner,
                row_offset,
                col_offset,
                label_width,
                HitTarget::PermissionChoice(choice),
            );
            col_offset += label_width;
        }
        lines.push(Line::from(spans));
    }

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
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
    let pad = " ".repeat(name_col_width.saturating_sub(entry.name.width()));

    if let Some(desc_budget) = inner_width.checked_sub(prefix_w + name_col_width + 2)
        && desc_budget > 0
    {
        let fits_shortcut = entry.description.width() + shortcut_w <= desc_budget;
        let mut spans = vec![
            Span::styled(format!("{prefix}{}{pad}", entry.name), name_style),
            Span::styled(
                format!(
                    "  {}",
                    truncate_to_width(&entry.description, desc_budget, ascii)
                ),
                detail_style,
            ),
        ];
        if fits_shortcut && let Some(shortcut) = shortcut_text {
            spans.push(Span::styled(shortcut, detail_style));
        }
        return Line::from(spans);
    }

    let name_budget = inner_width - prefix_w;
    let name = truncate_to_width(&entry.name, name_budget, ascii);
    Line::from(Span::styled(format!("{prefix}{name}"), name_style))
}

#[derive(Clone, Copy)]
struct InfoView<'a> {
    title: &'a str,
    body: &'a str,
    streaming: bool,
    scroll: &'a Cell<u16>,
    spinner: &'a str,
}

fn render_info_overlay(
    view: InfoView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let lines = info_body_lines(
        view.body,
        view.streaming,
        view.spinner,
        content_width,
        ctx,
        ascii,
    );
    let total_lines = lines.len();
    let visible_lines = usize::from(area.height.saturating_sub(2));
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped_scroll = view.scroll.get().min(max_scroll_u16);
    view.scroll.set(clamped_scroll);
    let scrollable = total_lines > visible_lines;

    let streaming_hint;
    let hint = if view.streaming {
        streaming_hint = if view.spinner.is_empty() {
            "streaming... Esc cancel".to_owned()
        } else {
            format!("{} streaming... Esc cancel", view.spinner)
        };
        streaming_hint.as_str()
    } else if view.body.is_empty() {
        "Esc close"
    } else if !scrollable {
        "c copy, Esc close"
    } else if ascii {
        "Up/Down scroll, c copy, Esc close"
    } else {
        "↑/↓ scroll, c copy, Esc close"
    };
    let block_title = format_overlay_title(
        view.title,
        hint,
        usize::from(area.width.saturating_sub(2)),
        ascii,
    );
    let mut block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    if scrollable && visible_lines > 0 {
        let first = usize::from(clamped_scroll) + 1;
        let last = (usize::from(clamped_scroll) + visible_lines).min(total_lines);
        let arrows = if clamped_scroll == 0 {
            if ascii { "v" } else { "↓" }
        } else if clamped_scroll >= max_scroll_u16 {
            if ascii { "^" } else { "↑" }
        } else if ascii {
            "^v"
        } else {
            "↑↓"
        };
        let indicator = format!(" {arrows} {first}-{last}/{total_lines} ");
        block = block.title_bottom(
            Line::from(Span::styled(indicator, ctx.theme.chrome.muted)).right_aligned(),
        );
    }

    let widget = Paragraph::new(lines)
        .scroll((clamped_scroll, 0))
        .block(block);
    frame.render_widget(widget, area);
}

fn info_body_lines(
    body: &str,
    streaming: bool,
    spinner: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    if body.is_empty() {
        let placeholder = if streaming {
            if spinner.is_empty() {
                "Thinking...".to_owned()
            } else {
                format!("{spinner} Thinking...")
            }
        } else {
            String::new()
        };
        return vec![Line::from(Span::styled(
            placeholder,
            ctx.theme.chrome.muted,
        ))];
    }
    let width_opt = (content_width > 0).then_some(content_width);
    let md_opts = MarkdownOptions::new(ctx.theme)
        .base_style(ctx.theme.overlay.item)
        .width(width_opt)
        .ascii(ascii);
    let rendered = render_markdown(body, &md_opts);
    let wrapped = wrap_lines(&rendered, usize::from(content_width));
    if wrapped.is_empty() {
        vec![Line::default()]
    } else {
        wrapped
    }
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
            hits.push_row_span(
                inner,
                header_rows + offset,
                0,
                usize::from(inner.width),
                hit_target(start + offset),
            );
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
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    use unicode_width::UnicodeWidthStr as _;

    use super::{OverlayChrome, fit_palette_row, overlay_height, render_overlay};
    use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget};
    use crate::render::hit_map::HitMap;
    use crate::style::theme::{RenderCtx, Theme};
    use crate::test_support::{buffer_text, line_text};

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

    #[test]
    fn info_overlay_renders_streaming_placeholder_and_scrolled_markdown() {
        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 60,
            theme: &theme,
            expanded: false,
        };

        let streaming = Overlay::info("btw: quick", "", true);
        let h = overlay_height(&streaming, ctx, 22, false);
        assert_eq!(h, 3);
        let mut terminal = Terminal::new(TestBackend::new(60, h)).expect("test terminal");
        let mut hits = HitMap::default();
        let chrome = OverlayChrome {
            search_icon: "?",
            spinner: "⠋",
            ascii: false,
        };
        terminal
            .draw(|frame| {
                render_overlay(
                    &streaming,
                    ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 60, h),
                    &mut hits,
                );
            })
            .expect("draw streaming info");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("btw: quick"));
        assert!(text.contains("⠋ streaming..."));
        assert!(text.contains("⠋ Thinking..."));

        let body = (1..=15)
            .map(|n| format!("Line {n}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let loaded = Overlay::info("btw: quick", body, false);
        let h = overlay_height(&loaded, ctx, 22, false);
        assert_eq!(h, 14);
        // Taller viewport allows the info overlay to grow beyond 12 body lines.
        assert_eq!(overlay_height(&loaded, ctx, 40, false), 31);
        // Short viewport falls back to MIN_INFO_BODY_LINES (4) + 2 borders = 6.
        assert_eq!(overlay_height(&loaded, ctx, 12, false), 6);

        let mut terminal = Terminal::new(TestBackend::new(60, h)).expect("test terminal");
        terminal
            .draw(|frame| {
                render_overlay(
                    &loaded,
                    ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 60, h),
                    &mut hits,
                );
            })
            .expect("draw top info");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("↑/↓ scroll, c copy, Esc close"));
        assert!(text.contains("↓ 1-12/29"));

        loaded.scroll_info(4, false);
        terminal
            .draw(|frame| {
                render_overlay(
                    &loaded,
                    ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 60, h),
                    &mut hits,
                );
            })
            .expect("draw loaded info");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("c copy"));
        assert!(text.contains("↑↓ 5-16/29"));
        assert!(!text.contains("Line 1\n"));
        assert!(text.contains("Line 3"));

        // Overshooting past the bottom clamps scroll in-place during render so scrolling back up
        // takes effect immediately.
        loaded.scroll_info(500, false);
        terminal
            .draw(|frame| {
                render_overlay(
                    &loaded,
                    ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 60, h),
                    &mut hits,
                );
            })
            .expect("draw overshot info");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("↑ 18-29/29"));
        let clamped = match &loaded {
            Overlay::Info { scroll, .. } => scroll.get(),
            _ => unreachable!(),
        };
        assert!(clamped < 500);
        loaded.scroll_info(1, true);
        assert!(matches!(&loaded, Overlay::Info { scroll, .. } if scroll.get() == clamped - 1));
    }

    #[test]
    fn info_overlay_omits_scroll_indicator_and_hint_when_content_fits() {
        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 60,
            theme: &theme,
            expanded: false,
        };
        let short = Overlay::info("btw: quick", "Short answer", false);
        let h = overlay_height(&short, ctx, 24, false);
        assert_eq!(h, 3);
        let mut terminal = Terminal::new(TestBackend::new(60, h)).expect("test terminal");
        let mut hits = HitMap::default();
        let chrome = OverlayChrome {
            search_icon: "?",
            spinner: "⠋",
            ascii: false,
        };
        terminal
            .draw(|frame| {
                render_overlay(
                    &short,
                    ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 60, h),
                    &mut hits,
                );
            })
            .expect("draw short info");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("(c copy, Esc close)"));
        assert!(!text.contains("scroll"));
        assert!(!text.contains("1-1/1"));
    }
}
