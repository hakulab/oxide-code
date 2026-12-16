//! Inline overlay and command palette rendering.

use std::cell::Cell;
use std::collections::HashSet;

use ox_protocol::plugin::{PluginManifest, PluginServiceState, PluginServiceStatus};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::hint_bar::hint_separator;
use super::{bordered_block, list_item_prefix, search_icon_prefix, visible_window};
use crate::app::{App, PluginLoadKind, first_line_compact};
use crate::input::overlay::{Overlay, PaletteEntry};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{clamp_wrapped_lines, truncate_to_width, wrap_lines};
use crate::style::theme::RenderCtx;

/// Maximum visible rows inside a select overlay.
const MAX_OVERLAY_ITEMS: u16 = 6;

/// Maximum visible read-only detail rows rendered below a select overlay's items.
const MAX_OVERLAY_DETAIL_LINES: usize = 6;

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
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    viewport_height: u16,
    ascii: bool,
) -> u16 {
    match overlay {
        Overlay::Select { details, .. } => {
            searchable_list_height(overlay.filtered_items().len(), details.len())
        }

        Overlay::Confirm {
            message,
            confirm_label,
            cancel_label,
            ..
        } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let message_rows =
                u16::try_from(confirm_message_lines(message, content_width, ctx, ascii).len())
                    .unwrap_or(u16::MAX);
            let button_rows = u16::try_from(
                confirm_button_rows(confirm_label, cancel_label, content_width).len(),
            )
            .unwrap_or(1);
            message_rows.saturating_add(3).saturating_add(button_rows)
        }

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => {
            searchable_list_height(overlay.filtered_palette_entries().len(), 0)
        }

        Overlay::Info {
            body, streaming, ..
        } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let lines = info_body_lines(body, *streaming, "", content_width, ctx, ascii).len();
            scrollable_overlay_height(lines, viewport_height)
        }

        Overlay::PluginStatus { .. } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let lines = plugin_status_lines(app, ctx, "", ascii, content_width).len();
            scrollable_overlay_height(lines, viewport_height)
        }
    }
}

fn scrollable_overlay_height(line_count: usize, viewport_height: u16) -> u16 {
    let max_body = viewport_height.saturating_sub(10).max(MIN_INFO_BODY_LINES);
    let body_rows = u16::try_from(line_count)
        .unwrap_or(max_body)
        .clamp(1, max_body);
    body_rows.saturating_add(2)
}

#[derive(Clone, Copy)]
pub(super) struct OverlayChrome<'a> {
    pub(super) search_icon: &'a str,
    pub(super) spinner: &'a str,
    pub(super) ascii: bool,
}

fn searchable_list_height(count: usize, detail_count: usize) -> u16 {
    let rows = u16::try_from(count)
        .unwrap_or(MAX_OVERLAY_ITEMS)
        .clamp(1, MAX_OVERLAY_ITEMS);
    let detail_rows = if detail_count == 0 {
        0
    } else {
        u16::try_from(detail_count.min(MAX_OVERLAY_DETAIL_LINES) + 1).unwrap_or(u16::MAX)
    };
    rows.saturating_add(4).saturating_add(detail_rows)
}

pub(super) fn render_overlay(
    app: &App,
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
            list,
            details,
        } => {
            let items = overlay.filtered_items();
            let view = ListView {
                title,
                query: &list.query,
                selected: list.selected,
                items: &items,
                details,
            };
            render_select_overlay(view, ctx, chrome, frame, area, hits);
        }

        Overlay::Confirm {
            title,
            message,
            selected,
            confirm_label,
            cancel_label,
        } => {
            let view = ConfirmView {
                title,
                message,
                selected: *selected,
                confirm_label,
                cancel_label,
            };
            render_confirm_overlay(view, ctx, chrome.ascii, frame, area, hits);
        }

        Overlay::Input { title, value, .. } => {
            render_input_overlay(title, value, ctx, chrome.ascii, frame, area);
        }

        Overlay::Palette { title, list } => {
            let entries = overlay.filtered_palette_entries();
            let view = ListView {
                title,
                query: &list.query,
                selected: list.selected,
                items: &entries,
                details: &[],
            };
            render_palette_overlay(view, ctx, chrome, frame, area, hits);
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

        Overlay::PluginStatus { scroll } => {
            render_plugin_status_overlay(app, scroll, ctx, chrome, frame, area);
        }
    }
}

#[derive(Clone, Copy)]
struct ListView<'a, T> {
    title: &'a str,
    query: &'a str,
    selected: usize,
    items: &'a [T],
    details: &'a [String],
}

fn render_select_overlay(
    view: ListView<'_, &str>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: "Enter select, Esc cancel",
            query: view.query,
            empty_label: "(no matches)",
            selected: view.selected,
            items: view.items,
            details: view.details,
            search_icon: chrome.search_icon,
            ascii: chrome.ascii,
        },
        ctx,
        frame,
        area,
        hits,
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
                            truncate_to_width(item, inner_width - prefix_w, chrome.ascii)
                        )
                    } else {
                        truncate_to_width(&prefix, inner_width, chrome.ascii)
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
    confirm_label: &'a str,
    cancel_label: &'a str,
}

const CONFIRM_BUTTON_GAP: &str = "  ";

fn confirm_button_rows(
    confirm_label: &str,
    cancel_label: &str,
    content_width: u16,
) -> Vec<Vec<(bool, String)>> {
    let buttons = [
        (true, format!(" {confirm_label} ")),
        (false, format!(" {cancel_label} ")),
    ];
    let max_width = usize::from(content_width);
    let gap_width = CONFIRM_BUTTON_GAP.width();
    let mut rows: Vec<Vec<(bool, String)>> = Vec::new();
    let mut current_row: Vec<(bool, String)> = Vec::new();
    let mut current_width = 0usize;

    for (choice, label) in buttons {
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

    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let mut lines = confirm_message_lines(view.message, content_width, ctx, ascii);
    lines.push(Line::default());

    let gap_width = CONFIRM_BUTTON_GAP.width();
    for row in confirm_button_rows(view.confirm_label, view.cancel_label, content_width) {
        let row_offset = lines.len();
        let mut spans = Vec::new();
        let mut col_offset = 0usize;
        for (idx, (choice, label)) in row.into_iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw(CONFIRM_BUTTON_GAP));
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
                HitTarget::ConfirmButton(choice),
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

fn render_palette_overlay(
    view: ListView<'_, &PaletteEntry>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    render_searchable_list_overlay(
        &SearchableListSpec {
            title: view.title,
            hint: "Enter run, Esc cancel",
            query: view.query,
            empty_label: "(no matching commands)",
            selected: view.selected,
            items: view.items,
            details: &[],
            search_icon: chrome.search_icon,
            ascii: chrome.ascii,
        },
        ctx,
        frame,
        area,
        hits,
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
                        chrome.ascii,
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
    let sep = hint_separator(ascii);
    render_scrollable_overlay(
        ScrollableOverlay {
            title: view.title,
            lines,
            scroll: view.scroll,
            ctx,
            ascii,
        },
        |scrollable| {
            if view.streaming {
                if view.spinner.is_empty() {
                    format!("streaming...{sep}Esc cancel")
                } else {
                    format!("{} streaming...{sep}Esc cancel", view.spinner)
                }
            } else if view.body.is_empty() {
                "Esc close".to_owned()
            } else if !scrollable {
                format!("c copy{sep}Esc close")
            } else {
                let scroll_key = if ascii { "Up/Down" } else { "↑/↓" };
                format!("{scroll_key} scroll{sep}c copy{sep}Esc close")
            }
        },
        frame,
        area,
    );
}

fn scroll_position_indicator(
    clamped_scroll: u16,
    max_scroll: u16,
    visible_lines: usize,
    total_lines: usize,
    ascii: bool,
) -> String {
    let first = usize::from(clamped_scroll) + 1;
    let last = (usize::from(clamped_scroll) + visible_lines).min(total_lines);
    let arrows = if clamped_scroll == 0 {
        if ascii { "v" } else { "↓" }
    } else if clamped_scroll >= max_scroll {
        if ascii { "^" } else { "↑" }
    } else if ascii {
        "^v"
    } else {
        "↑↓"
    };
    format!(" {arrows} {first}-{last}/{total_lines} ")
}

fn render_plugin_status_overlay(
    app: &App,
    scroll: &Cell<u16>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
) {
    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let lines = plugin_status_lines(app, ctx, chrome.spinner, chrome.ascii, content_width);
    let sep = hint_separator(chrome.ascii);
    render_scrollable_overlay(
        ScrollableOverlay {
            title: "Plugins",
            lines,
            scroll,
            ctx,
            ascii: chrome.ascii,
        },
        |scrollable| {
            if scrollable {
                let scroll_key = if chrome.ascii { "Up/Down" } else { "↑/↓" };
                format!("{scroll_key} scroll{sep}r reload{sep}Esc close")
            } else {
                format!("r reload{sep}Esc close")
            }
        },
        frame,
        area,
    );
}

struct ScrollableOverlay<'a> {
    title: &'a str,
    lines: Vec<Line<'static>>,
    scroll: &'a Cell<u16>,
    ctx: RenderCtx<'a>,
    ascii: bool,
}

fn render_scrollable_overlay(
    overlay: ScrollableOverlay<'_>,
    footer_hint: impl FnOnce(bool) -> String,
    frame: &mut Frame,
    area: Rect,
) {
    let ScrollableOverlay {
        title,
        lines,
        scroll,
        ctx,
        ascii,
    } = overlay;
    let total_lines = lines.len();
    let visible_lines = usize::from(area.height.saturating_sub(2));
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped_scroll = scroll.get().min(max_scroll_u16);
    scroll.set(clamped_scroll);
    let scrollable = total_lines > visible_lines;

    let border_budget = usize::from(area.width.saturating_sub(2));
    let block_title = format_overlay_title(title, "", border_budget, ascii);
    let mut block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);

    let hint_body = footer_hint(scrollable);
    let hint = (!hint_body.is_empty()).then(|| format!(" {hint_body} "));
    if scrollable && visible_lines > 0 {
        let indicator = scroll_position_indicator(
            clamped_scroll,
            max_scroll_u16,
            visible_lines,
            total_lines,
            ascii,
        );
        let hint_budget = border_budget.saturating_sub(indicator.width());
        if let Some(hint) = hint.as_deref()
            && hint_budget >= 4
        {
            block = block.title_bottom(Line::from(Span::styled(
                truncate_to_width(hint, hint_budget, ascii),
                ctx.theme.chrome.muted,
            )));
        }
        if indicator.width() <= border_budget {
            block = block.title_bottom(
                Line::from(Span::styled(indicator, ctx.theme.chrome.muted)).right_aligned(),
            );
        }
    } else if let Some(hint) = hint.as_deref()
        && border_budget > 0
    {
        block = block.title_bottom(Line::from(Span::styled(
            truncate_to_width(hint, border_budget, ascii),
            ctx.theme.chrome.muted,
        )));
    }

    let widget = Paragraph::new(lines)
        .scroll((clamped_scroll, 0))
        .block(block);
    frame.render_widget(widget, area);
}

struct StatusRow<'a> {
    indent: &'a str,
    icon: &'a str,
    icon_style: Style,
    name: &'a str,
    name_style: Style,
    version: Option<&'a str>,
    detail: &'a str,
    detail_style: Style,
}

struct StatusGlyphs<'a> {
    ok: &'a str,
    error: &'a str,
    restart: &'a str,
    warn: &'a str,
    inactive: &'a str,
    ascii: bool,
}

fn plugin_status_lines(
    app: &App,
    ctx: RenderCtx<'_>,
    spinner: &str,
    ascii: bool,
    content_width: u16,
) -> Vec<Line<'static>> {
    let cfg_glyphs = &app.tui_config().glyphs;
    let glyphs = StatusGlyphs {
        ok: cfg_glyphs.tool_ok.as_str(),
        error: cfg_glyphs.tool_error.as_str(),
        restart: if ascii { "~" } else { "↻" },
        warn: if ascii { "!" } else { "⚠" },
        inactive: if ascii { "*" } else { "·" },
        ascii,
    };
    let max_w = usize::from(content_width);
    let mut lines = Vec::new();

    if let Some(kind) = app.plugin_load_kind() {
        lines.push(plugin_loading_row(kind, spinner, ctx, max_w, ascii));
    }

    let mut listed: HashSet<&str> = HashSet::new();
    for client in app.plugins() {
        let manifest = client.manifest();
        listed.insert(manifest.name.as_str());
        push_plugin_client_rows(app, client, ctx, &glyphs, max_w, &mut lines);
    }

    for name in app.unavailable_plugins() {
        if listed.insert(name.as_str()) {
            let detail = format_unavailable_detail(app.unavailable_plugin_reason(name));
            lines.push(fit_status_row(
                &StatusRow {
                    indent: "",
                    icon: glyphs.error,
                    icon_style: ctx.theme.tool.error,
                    name,
                    name_style: ctx.theme.tool.error,
                    version: None,
                    detail: &detail,
                    detail_style: ctx.theme.tool.error,
                },
                max_w,
                ascii,
            ));
        }
    }

    if listed.is_empty() && !app.is_loading_plugins() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("No plugins configured", max_w, ascii),
            ctx.theme.chrome.muted,
        )));
    }

    if app.statusline().enabled {
        lines.push(statusline_health_row(app, ctx, &glyphs, max_w));
    }

    lines
}

fn plugin_loading_row(
    kind: PluginLoadKind,
    spinner: &str,
    ctx: RenderCtx<'_>,
    max_w: usize,
    ascii: bool,
) -> Line<'static> {
    let label = match kind {
        PluginLoadKind::Startup => "Loading plugins...",
        PluginLoadKind::Reload => "Reloading plugins...",
    };
    if spinner.is_empty() {
        Line::from(Span::styled(
            truncate_to_width(label, max_w, ascii),
            ctx.theme.overlay.title,
        ))
    } else {
        fit_status_row(
            &StatusRow {
                indent: "",
                icon: spinner,
                icon_style: ctx.theme.tool.running,
                name: label,
                name_style: ctx.theme.overlay.title,
                version: None,
                detail: "",
                detail_style: ctx.theme.chrome.muted,
            },
            max_w,
            ascii,
        )
    }
}

fn push_plugin_client_rows(
    app: &App,
    client: &ox_core::plugin::PluginClient,
    ctx: RenderCtx<'_>,
    glyphs: &StatusGlyphs<'_>,
    max_w: usize,
    lines: &mut Vec<Line<'static>>,
) {
    let manifest = client.manifest();
    let name = manifest.name.as_str();
    let version = (!manifest.version.is_empty()).then(|| {
        if manifest.version.starts_with('v') {
            manifest.version.clone()
        } else {
            format!("v{}", manifest.version)
        }
    });
    let restarting = app
        .restarting_plugins()
        .iter()
        .find(|entry| entry.plugin == name);
    let unavailable = client.is_unavailable() || app.unavailable_plugins().contains(name);
    let has_service_issues = manifest
        .services
        .iter()
        .any(|service| service.state != PluginServiceState::Ready);

    let (icon, icon_style, name_style, detail, detail_style) = if let Some(restart) = restarting {
        (
            glyphs.restart,
            ctx.theme.tool.running,
            ctx.theme.overlay.title,
            format!(
                "restarting (attempt {}/{})",
                restart.attempt, restart.max_attempts
            ),
            ctx.theme.tool.running,
        )
    } else if unavailable {
        (
            glyphs.error,
            ctx.theme.tool.error,
            ctx.theme.tool.error,
            format_unavailable_detail(app.unavailable_plugin_reason(name)),
            ctx.theme.tool.error,
        )
    } else if has_service_issues {
        (
            glyphs.warn,
            ctx.theme.tool.running,
            ctx.theme.overlay.title,
            summarize_plugin_manifest(manifest),
            ctx.theme.chrome.muted,
        )
    } else {
        (
            glyphs.ok,
            ctx.theme.tool.ok,
            ctx.theme.overlay.title,
            summarize_plugin_manifest(manifest),
            ctx.theme.chrome.muted,
        )
    };
    lines.push(fit_status_row(
        &StatusRow {
            indent: "",
            icon,
            icon_style,
            name,
            name_style,
            version: version.as_deref(),
            detail: &detail,
            detail_style,
        },
        max_w,
        glyphs.ascii,
    ));

    if !unavailable {
        for service in &manifest.services {
            lines.push(plugin_service_row(service, ctx, glyphs, max_w));
        }
    }
}

fn plugin_service_row(
    service: &PluginServiceStatus,
    ctx: RenderCtx<'_>,
    glyphs: &StatusGlyphs<'_>,
    max_w: usize,
) -> Line<'static> {
    let (icon, icon_style, name_style, detail, detail_style) = match service.state {
        PluginServiceState::Ready => (
            glyphs.ok,
            ctx.theme.tool.ok,
            ctx.theme.overlay.item,
            service
                .summary
                .as_deref()
                .and_then(first_line_compact)
                .unwrap_or_else(|| "ready".to_owned()),
            ctx.theme.chrome.muted,
        ),
        PluginServiceState::Degraded => (
            glyphs.warn,
            ctx.theme.tool.running,
            ctx.theme.tool.running,
            format_service_detail(service, "degraded"),
            ctx.theme.chrome.muted,
        ),
        PluginServiceState::Failed => (
            glyphs.error,
            ctx.theme.tool.error,
            ctx.theme.tool.error,
            format_service_detail(service, "failed"),
            ctx.theme.tool.error,
        ),
    };
    fit_status_row(
        &StatusRow {
            indent: "  ",
            icon,
            icon_style,
            name: &service.name,
            name_style,
            version: None,
            detail: &detail,
            detail_style,
        },
        max_w,
        glyphs.ascii,
    )
}

fn statusline_health_row(
    app: &App,
    ctx: RenderCtx<'_>,
    glyphs: &StatusGlyphs<'_>,
    max_w: usize,
) -> Line<'static> {
    let active = !app.statusline_lines().is_empty();
    let custom = app.statusline().command.is_some();
    let (icon, icon_style, name_style, detail) = match (active, custom) {
        (true, false) => (
            glyphs.ok,
            ctx.theme.tool.ok,
            ctx.theme.overlay.title,
            "active",
        ),
        (true, true) => (
            glyphs.ok,
            ctx.theme.tool.ok,
            ctx.theme.overlay.title,
            "custom command",
        ),
        (false, false) => (
            glyphs.inactive,
            ctx.theme.chrome.muted,
            ctx.theme.overlay.item,
            "inactive",
        ),
        (false, true) => (
            glyphs.inactive,
            ctx.theme.chrome.muted,
            ctx.theme.overlay.item,
            "custom command (inactive)",
        ),
    };
    fit_status_row(
        &StatusRow {
            indent: "",
            icon,
            icon_style,
            name: "statusline",
            name_style,
            version: None,
            detail,
            detail_style: ctx.theme.chrome.muted,
        },
        max_w,
        glyphs.ascii,
    )
}

fn summarize_plugin_manifest(manifest: &PluginManifest) -> String {
    let mut parts = Vec::new();
    let count_part = |count: usize, singular: &str, plural: &str| {
        format!("{count} {}", crate::pluralize(count, singular, plural))
    };
    if !manifest.tools.is_empty() {
        parts.push(count_part(manifest.tools.len(), "tool", "tools"));
    }
    if !manifest.commands.is_empty() {
        parts.push(count_part(manifest.commands.len(), "command", "commands"));
    }
    if !manifest.hooks.is_empty() {
        parts.push(count_part(manifest.hooks.len(), "hook", "hooks"));
    }
    if !manifest.prompt_sections.is_empty() {
        parts.push(count_part(
            manifest.prompt_sections.len(),
            "prompt",
            "prompts",
        ));
    }
    if !manifest.attachment_converters.is_empty() {
        parts.push(count_part(
            manifest.attachment_converters.len(),
            "converter",
            "converters",
        ));
    }
    if manifest.compaction {
        parts.push("compaction".to_owned());
    }
    if parts.is_empty() {
        "ready".to_owned()
    } else {
        parts.join(", ")
    }
}

fn format_unavailable_detail(reason: Option<&str>) -> String {
    match reason.and_then(first_line_compact) {
        Some(summary) => format!("unavailable: {summary}"),
        None => "unavailable".to_owned(),
    }
}

fn format_service_detail(service: &PluginServiceStatus, fallback: &str) -> String {
    service
        .error
        .as_deref()
        .or(service.summary.as_deref())
        .and_then(first_line_compact)
        .unwrap_or_else(|| fallback.to_owned())
}

fn fit_status_row(row: &StatusRow<'_>, max_width: usize, ascii: bool) -> Line<'static> {
    if max_width == 0 {
        return Line::default();
    }
    let mut spans = Vec::new();
    let mut remaining = max_width;

    if !row.indent.is_empty() {
        let indent_w = row.indent.width();
        if indent_w >= remaining {
            return Line::from(Span::raw(truncate_to_width(row.indent, remaining, ascii)));
        }
        spans.push(Span::raw(row.indent.to_owned()));
        remaining -= indent_w;
    }

    let icon_prefix = format!("{} ", row.icon);
    let icon_w = icon_prefix.width();
    if icon_w >= remaining {
        spans.push(Span::styled(
            truncate_to_width(&icon_prefix, remaining, ascii),
            row.icon_style,
        ));
        return Line::from(spans);
    }
    spans.push(Span::styled(icon_prefix, row.icon_style));
    remaining -= icon_w;

    let name_w = row.name.width();
    if name_w >= remaining {
        spans.push(Span::styled(
            truncate_to_width(row.name, remaining, ascii),
            row.name_style,
        ));
        return Line::from(spans);
    }
    spans.push(Span::styled(row.name.to_owned(), row.name_style));
    remaining -= name_w;

    if let Some(version) = row.version {
        let version_text = format!(" {version}");
        let version_w = version_text.width();
        if version_w <= remaining {
            spans.push(Span::styled(version_text, row.detail_style));
            remaining -= version_w;
        }
    }

    if !row.detail.is_empty() && remaining > 2 {
        spans.push(Span::raw("  "));
        remaining -= 2;
        spans.push(Span::styled(
            truncate_to_width(row.detail, remaining, ascii),
            row.detail_style,
        ));
    }

    Line::from(spans)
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
    details: &'a [String],
    search_icon: &'a str,
    ascii: bool,
}

fn render_searchable_list_overlay<T>(
    spec: &SearchableListSpec<'_, T>,
    ctx: RenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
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
    if !hint.is_empty() {
        let full = format!(" {title} ({hint}) ");
        if full.width() <= max_width {
            return full;
        }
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
    use crate::app::App;
    use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget};
    use crate::render::hit_map::{HitMap, HitTarget};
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

        assert_eq!(render(43), ">  /clear        Clear transcript  [Ctrl+L]");
        assert_eq!(render(42), ">  /clear        Clear transcript");
        assert_eq!(render(25), ">  /clear        Clear t…");
        assert_eq!(render(17), ">  /clear");
        assert_eq!(render(9), ">  /clear");
        assert_eq!(render(7), ">  /cl…");
        assert_eq!(render(3), ">  ");
        assert_eq!(render(2), ">…");
        assert_eq!(render(0), "");
    }

    fn draw_overlay_text(
        app: &App,
        overlay: &Overlay,
        ctx: RenderCtx<'_>,
        width: u16,
        height: u16,
    ) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        let mut hits = HitMap::default();
        let chrome = OverlayChrome {
            search_icon: "?",
            spinner: "⠋",
            ascii: false,
        };
        terminal
            .draw(|frame| {
                render_overlay(
                    app,
                    overlay,
                    ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, width, height),
                    &mut hits,
                );
            })
            .expect("draw overlay");
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn info_overlay_renders_streaming_placeholder_and_scrolled_markdown() {
        let app = App::new("test-model");
        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 60,
            theme: &theme,
            expanded: false,
        };

        let streaming = Overlay::info("btw: quick", "", true);
        let h = overlay_height(&app, &streaming, ctx, 22, false);
        assert_eq!(h, 3);
        let text = draw_overlay_text(&app, &streaming, ctx, 60, h);
        assert!(text.contains("btw: quick"));
        assert!(text.contains("⠋ streaming..."));
        assert!(text.contains("⠋ Thinking..."));

        let body = (1..=15)
            .map(|n| format!("Line {n}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let loaded = Overlay::info("btw: quick", body, false);
        let h = overlay_height(&app, &loaded, ctx, 22, false);
        assert_eq!(h, 14);
        assert_eq!(overlay_height(&app, &loaded, ctx, 40, false), 31);
        assert_eq!(overlay_height(&app, &loaded, ctx, 12, false), 6);

        let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
        assert!(text.contains("↑/↓ scroll · c copy · Esc close"));
        assert!(text.contains("↓ 1-12/29"));

        loaded.scroll_info(4, false);
        let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
        assert!(text.contains("c copy"));
        assert!(text.contains("↑↓ 5-16/29"));
        assert!(!text.contains("Line 1\n"));
        assert!(text.contains("Line 3"));

        loaded.scroll_info(500, false);
        let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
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
        let app = App::new("test-model");
        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 60,
            theme: &theme,
            expanded: false,
        };
        let short = Overlay::info("btw: quick", "Short answer", false);
        let h = overlay_height(&app, &short, ctx, 24, false);
        assert_eq!(h, 3);
        let text = draw_overlay_text(&app, &short, ctx, 60, h);
        assert!(text.contains("c copy · Esc close"));
        assert!(!text.contains("scroll"));
        assert!(!text.contains("1-1/1"));
    }

    #[test]
    fn confirm_overlay_renders_custom_labels_and_wraps_buttons_when_narrow() {
        let app = App::new("test-model");
        let theme = Theme::default();
        let wide_ctx = RenderCtx {
            width: 40,
            theme: &theme,
            expanded: false,
        };
        let narrow_ctx = RenderCtx {
            width: 18,
            theme: &theme,
            expanded: false,
        };
        let chrome = OverlayChrome {
            search_icon: "?",
            spinner: "⠋",
            ascii: false,
        };

        let permission = Overlay::permission("Permission Required", "Allow `bash`?");
        let wide_h = overlay_height(&app, &permission, wide_ctx, 20, false);
        let narrow_h = overlay_height(&app, &permission, narrow_ctx, 20, false);
        assert_eq!(wide_h, 5);
        assert!(
            narrow_h > wide_h,
            "narrow width should wrap permission buttons onto an extra row"
        );

        let mut terminal = Terminal::new(TestBackend::new(18, narrow_h)).expect("test terminal");
        let mut hits = HitMap::default();
        terminal
            .draw(|frame| {
                render_overlay(
                    &app,
                    &permission,
                    narrow_ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 18, narrow_h),
                    &mut hits,
                );
            })
            .expect("draw wrapped permission overlay");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("[y] Allow"));
        assert!(text.contains("[n] Deny"));

        let allow_row = text
            .lines()
            .position(|line| line.contains("[y] Allow"))
            .expect("allow button row");
        let deny_row = text
            .lines()
            .position(|line| line.contains("[n] Deny"))
            .expect("deny button row");
        assert_ne!(
            allow_row, deny_row,
            "buttons should render on separate rows"
        );
        assert_eq!(
            hits.hit_test(3, u16::try_from(allow_row).expect("row fits in u16"),),
            Some(HitTarget::ConfirmButton(true))
        );
        assert_eq!(
            hits.hit_test(3, u16::try_from(deny_row).expect("row fits in u16"),),
            Some(HitTarget::ConfirmButton(false))
        );
    }

    async fn connect_test_plugin(
        name: &str,
        version: &str,
        tools: Vec<ox_core::plugin::ToolDefinition>,
        services: Vec<ox_protocol::plugin::PluginServiceStatus>,
    ) -> std::sync::Arc<ox_core::plugin::PluginClient> {
        let manifest = ox_core::plugin::PluginManifest {
            name: name.into(),
            version: version.into(),
            protocol_version: None,
            supported_protocol_versions: Vec::new(),
            capabilities: ox_core::plugin::PluginCapabilities::default(),
            tools,
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: false,
            services,
        };
        std::sync::Arc::new(
            ox_core::test_support::ScriptedPlugin::new(manifest)
                .connect()
                .await
                .expect("connect scripted plugin"),
        )
    }

    #[tokio::test]
    async fn plugin_status_overlay_renders_loading_plugins_services_statusline_and_scrolls() {
        use ox_core::plugin::{PluginLifecycleEvent, ToolDefinition};
        use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
        use serde_json::json;

        use crate::app::PluginLoadKind;
        use crate::render::statusline::parse_ansi_lines;

        let tools_plugin = connect_test_plugin(
            "tools",
            "1.2.0",
            vec![ToolDefinition {
                name: "read".into(),
                description: "Read file".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                display_arg: None,
            }],
            Vec::new(),
        )
        .await;
        let bridge_plugin = connect_test_plugin(
            "bridge",
            "0.4.0",
            Vec::new(),
            vec![
                PluginServiceStatus {
                    name: "docs".into(),
                    state: PluginServiceState::Ready,
                    summary: Some("3 tools".into()),
                    error: None,
                },
                PluginServiceStatus {
                    name: "search".into(),
                    state: PluginServiceState::Degraded,
                    summary: Some("slow index".into()),
                    error: None,
                },
                PluginServiceStatus {
                    name: "remote".into(),
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: Some("connection refused".into()),
                },
            ],
        )
        .await;

        let mut app = App::new("test-model").with_plugins(vec![tools_plugin, bridge_plugin]);
        app.set_statusline_lines(parse_ansi_lines(["model | 12%"]));
        app.begin_plugin_load(PluginLoadKind::Reload);
        app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
            plugin: "broken".into(),
            reason: "spawn failed".into(),
        });

        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 72,
            theme: &theme,
            expanded: false,
        };
        let overlay = Overlay::plugin_status();
        let h = overlay_height(&app, &overlay, ctx, 24, false);
        assert!(h >= 8, "expected height >= 8, got {h}");

        let text = draw_overlay_text(&app, &overlay, ctx, 72, h);
        assert!(text.contains("Plugins"));
        assert!(text.contains("⠋ Reloading plugins..."));
        assert!(text.contains("✓ tools v1.2.0  1 tool"));
        assert!(text.contains("⚠ bridge v0.4.0  ready"));
        assert!(text.contains("  ✓ docs  3 tools"));
        assert!(text.contains("  ⚠ search  slow index"));
        assert!(text.contains("  ✗ remote  connection refused"));
        assert!(text.contains("✗ broken  unavailable: spawn failed"));
        assert!(text.contains("✓ statusline  active"));
        assert!(text.contains("r reload · Esc close"));
        assert!(!text.contains("scroll"));

        overlay.scroll_info(2, false);
        let scrolled = draw_overlay_text(&app, &overlay, ctx, 72, 6);
        assert!(scrolled.contains("↑/↓ scroll · r reload · Esc close"));
        assert!(scrolled.contains("↑↓ 3-6/"));
        assert!(!scrolled.contains("Reloading plugins..."));
    }
}
