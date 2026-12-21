//! Inline overlay and command palette rendering.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::hint_bar::hint_separator;
use super::{
    bordered_block, line_cursor_col, list_item_prefix, place_line_cursor, search_icon_prefix,
    visible_window,
};
use crate::app::{App, TopScrollState};
use crate::input::inspector::{InspectorItem, InspectorState, InspectorStatus};
use crate::input::overlay::{Overlay, PaletteEntry, PermissionChoice};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{truncate_to_width, wrap_lines, wrap_markdown_lines};
use crate::style::theme::RenderCtx;

const MAX_OVERLAY_ITEMS: u16 = 6;
const MAX_OVERLAY_DETAIL_LINES: usize = 6;
const MIN_CONFIRM_BODY_LINES: u16 = 4;
const MIN_INFO_BODY_LINES: u16 = 4;
const OVERLAY_HORIZONTAL_PADDING: u16 = 1;
const OVERLAY_HORIZONTAL_CHROME: u16 = 2 + OVERLAY_HORIZONTAL_PADDING * 2;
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
            let button_rows = u16::try_from(
                confirm_button_rows(confirm_label, cancel_label, content_width).len(),
            )
            .unwrap_or(1);
            let fixed_rows = 3_u16.saturating_add(button_rows);
            let max_body = prompt_max_body_rows(fixed_rows, viewport_height);
            let message_rows = confirm_message_lines(
                message,
                None,
                content_width,
                usize::from(max_body),
                ctx,
                ascii,
            )
            .len();
            prompt_overlay_height(message_rows, fixed_rows, viewport_height)
        }

        Overlay::Permission {
            message,
            arguments,
            session_rule,
            allow_session,
            ..
        } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let rule_rows: u16 = if session_rule.is_some() { 2 } else { 0 };
            let button_rows =
                u16::try_from(permission_button_rows(*allow_session, content_width).len())
                    .unwrap_or(1);
            let fixed_rows = rule_rows.saturating_add(3).saturating_add(button_rows);
            let max_body = prompt_max_body_rows(fixed_rows, viewport_height);
            let message_rows = confirm_message_lines(
                message,
                arguments.as_deref(),
                content_width,
                usize::from(max_body),
                ctx,
                ascii,
            )
            .len();
            prompt_overlay_height(message_rows, fixed_rows, viewport_height)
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

        Overlay::Inspector(state) => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let rendered = build_inspector_lines(app, state, ctx, "", ascii, content_width);
            scrollable_overlay_height(rendered.lines.len(), viewport_height)
        }
    }
}

fn prompt_max_body_rows(fixed_rows: u16, viewport_height: u16) -> u16 {
    viewport_height
        .saturating_sub(6)
        .saturating_sub(fixed_rows)
        .max(MIN_CONFIRM_BODY_LINES)
}

fn prompt_overlay_height(message_lines: usize, fixed_rows: u16, viewport_height: u16) -> u16 {
    let max_body = prompt_max_body_rows(fixed_rows, viewport_height);
    let body_rows = u16::try_from(message_lines)
        .unwrap_or(max_body)
        .clamp(1, max_body);
    body_rows.saturating_add(fixed_rows)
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
                cursor: list.cursor,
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
            scroll,
        } => {
            let view = ConfirmView {
                title,
                message,
                selected: *selected,
                confirm_label,
                cancel_label,
                scroll,
            };
            render_confirm_overlay(view, ctx, chrome.ascii, frame, area, hits);
        }

        Overlay::Permission {
            title,
            message,
            arguments,
            session_rule,
            allow_session,
            selected,
            scroll,
        } => {
            let view = PermissionView {
                title,
                message,
                arguments: arguments.as_deref(),
                session_rule: session_rule.as_deref(),
                allow_session: *allow_session,
                selected: *selected,
                scroll,
            };
            render_permission_overlay(view, ctx, chrome.ascii, frame, area, hits);
        }

        Overlay::Input {
            title,
            value,
            cursor,
        } => {
            render_input_overlay(title, value, *cursor, ctx, chrome.ascii, frame, area);
        }

        Overlay::Palette { title, list } => {
            let entries = overlay.filtered_palette_entries();
            let view = ListView {
                title,
                query: &list.query,
                cursor: list.cursor,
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

        Overlay::Inspector(state) => {
            render_inspector_overlay(app, state, ctx, chrome, frame, area, hits);
        }
    }
}

#[derive(Clone, Copy)]
struct ListView<'a, T> {
    title: &'a str,
    query: &'a str,
    cursor: usize,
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
            cursor: view.cursor,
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
    scroll: &'a TopScrollState,
}

#[derive(Clone, Copy)]
struct PermissionView<'a> {
    title: &'a str,
    message: &'a str,
    arguments: Option<&'a str>,
    session_rule: Option<&'a str>,
    allow_session: bool,
    selected: PermissionChoice,
    scroll: &'a TopScrollState,
}

const CONFIRM_BUTTON_GAP: &str = "  ";

fn confirm_button_rows(
    confirm_label: &str,
    cancel_label: &str,
    content_width: u16,
) -> Vec<Vec<(bool, String)>> {
    let buttons = vec![
        (true, format!(" {confirm_label} ")),
        (false, format!(" {cancel_label} ")),
    ];
    wrap_button_rows(buttons, content_width)
}

fn permission_button_rows(
    allow_session: bool,
    content_width: u16,
) -> Vec<Vec<(PermissionChoice, String)>> {
    let buttons = PermissionChoice::options(allow_session)
        .iter()
        .map(|&choice| {
            let label = choice.label();
            (choice, format!(" {label} "))
        })
        .collect();
    wrap_button_rows(buttons, content_width)
}

fn wrap_button_rows<T: Copy>(
    buttons: Vec<(T, String)>,
    content_width: u16,
) -> Vec<Vec<(T, String)>> {
    let max_width = usize::from(content_width);
    let gap_width = CONFIRM_BUTTON_GAP.width();
    let mut rows: Vec<Vec<(T, String)>> = Vec::new();
    let mut current_row: Vec<(T, String)> = Vec::new();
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

struct ButtonPromptView<'a, T> {
    title: &'a str,
    hint: &'a str,
    message: &'a str,
    arguments: Option<&'a str>,
    session_rule: Option<&'a str>,
    selected: T,
    scroll: &'a TopScrollState,
    button_rows: Vec<Vec<(T, String)>>,
}

fn render_confirm_overlay(
    view: ConfirmView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let prompt = ButtonPromptView {
        title: view.title,
        hint: "y/n, Esc cancel",
        message: view.message,
        arguments: None,
        session_rule: None,
        selected: view.selected,
        scroll: view.scroll,
        button_rows: confirm_button_rows(
            view.confirm_label,
            view.cancel_label,
            area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME),
        ),
    };
    render_button_prompt_overlay(
        prompt,
        HitTarget::ConfirmButton,
        ctx,
        ascii,
        frame,
        area,
        hits,
    );
}

fn render_permission_overlay(
    view: PermissionView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let prompt = ButtonPromptView {
        title: view.title,
        hint: if view.allow_session {
            "y/a/n/d, Esc cancel"
        } else {
            "y/n, Esc cancel"
        },
        message: view.message,
        arguments: view.arguments,
        session_rule: view.session_rule,
        selected: view.selected,
        scroll: view.scroll,
        button_rows: permission_button_rows(
            view.allow_session,
            area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME),
        ),
    };
    render_button_prompt_overlay(
        prompt,
        HitTarget::PermissionButton,
        ctx,
        ascii,
        frame,
        area,
        hits,
    );
}

fn render_button_prompt_overlay<T: Copy + Eq>(
    view: ButtonPromptView<'_, T>,
    to_hit_target: impl Fn(T) -> HitTarget,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let border_budget = usize::from(area.width.saturating_sub(2));
    let block_title = format_overlay_title(view.title, view.hint, border_budget, ascii);
    let mut block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    let inner = block.inner(area);

    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let rule_rows = if view.session_rule.is_some() { 2 } else { 0 };
    let footer_rows = rule_rows + 1 + view.button_rows.len();
    let visible_body_rows = usize::from(inner.height).saturating_sub(footer_rows);
    let message_lines = confirm_message_lines(
        view.message,
        view.arguments,
        content_width,
        visible_body_rows,
        ctx,
        ascii,
    );
    let total_body_rows = message_lines.len();
    let max_scroll = total_body_rows.saturating_sub(visible_body_rows);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let visible_u16 = u16::try_from(visible_body_rows).unwrap_or(u16::MAX);
    let clamped_scroll = view.scroll.record_viewport(visible_u16, max_scroll_u16);

    if total_body_rows > visible_body_rows && visible_body_rows > 0 {
        let indicator = scroll_position_indicator(
            clamped_scroll,
            max_scroll_u16,
            visible_body_rows,
            total_body_rows,
            ascii,
        );
        let scroll_hint = if ascii {
            " Up/Down scroll "
        } else {
            " ↑/↓ scroll "
        };
        let hint_budget = border_budget.saturating_sub(indicator.width());
        if hint_budget >= scroll_hint.width() {
            block = block.title_bottom(Line::from(Span::styled(
                scroll_hint,
                ctx.theme.chrome.muted,
            )));
        }
        if indicator.width() <= border_budget {
            block = block.title_bottom(
                Line::from(Span::styled(indicator, ctx.theme.chrome.muted)).right_aligned(),
            );
        }
    }

    let mut lines: Vec<Line<'static>> = message_lines
        .into_iter()
        .skip(usize::from(clamped_scroll))
        .take(visible_body_rows)
        .collect();
    if let Some(rule) = view.session_rule {
        lines.push(Line::default());
        lines.push(session_rule_line(rule, content_width, ctx, ascii));
    }
    lines.push(Line::default());

    let gap_width = CONFIRM_BUTTON_GAP.width();
    for row in view.button_rows {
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
                to_hit_target(choice),
            );
            col_offset += label_width;
        }
        lines.push(Line::from(spans));
    }

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);
}

fn session_rule_line(
    rule: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Line<'static> {
    const PREFIX: &str = "Session rule: ";
    let max_width = usize::from(content_width);
    let prefix_width = PREFIX.width();
    if max_width <= prefix_width {
        return Line::from(Span::styled(
            truncate_to_width(PREFIX, max_width, ascii),
            ctx.theme.chrome.muted,
        ));
    }
    let rule_budget = max_width - prefix_width;
    let clean_rule = crate::sanitize_body_line(rule);
    let truncated_rule = truncate_to_width(&clean_rule, rule_budget, ascii);
    Line::from(vec![
        Span::styled(PREFIX, ctx.theme.chrome.muted),
        Span::styled(truncated_rule, ctx.theme.overlay.title),
    ])
}

fn confirm_message_lines(
    message: &str,
    arguments: Option<&str>,
    content_width: u16,
    max_body_rows: usize,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let width_opt = (content_width > 0).then_some(content_width);
    let md_opts = MarkdownOptions::new(ctx.theme)
        .base_style(ctx.theme.overlay.title)
        .width(width_opt)
        .ascii(ascii);
    let rendered = render_markdown(message, &md_opts);
    let mut wrapped = wrap_markdown_lines(&rendered, usize::from(content_width));
    if let Some(arguments) = arguments {
        let clean_args = crate::sanitize_body_line(arguments);
        let arg_lines = wrap_lines(
            &[Line::from(Span::styled(
                clean_args,
                ctx.theme.markdown.inline_code,
            ))],
            usize::from(content_width),
        );
        let needs_separator =
            !wrapped.is_empty() && !wrapped.last().is_some_and(|l| l.spans.is_empty());
        let fits_with_separator = wrapped.len() + 1 + arg_lines.len() <= max_body_rows;
        let already_overflows = wrapped.len() + arg_lines.len() > max_body_rows;
        if needs_separator && (fits_with_separator || already_overflows) {
            wrapped.push(Line::default());
        }
        wrapped.extend(arg_lines);
    }
    if wrapped.is_empty() {
        return vec![Line::default()];
    }
    wrapped
}

fn render_input_overlay(
    title: &str,
    value: &str,
    cursor: usize,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let block_title = format_overlay_title(
        title,
        "Enter confirm, Esc cancel",
        usize::from(area.width.saturating_sub(2)),
        ascii,
    );
    let block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    let inner = block.inner(area);
    let max_width = usize::from(inner.width);
    let (visible, cursor_col) = slice_horizontal_input_window(value, cursor, max_width);
    let widget = Paragraph::new(visible).block(block);
    frame.render_widget(widget, area);

    place_line_cursor(inner, cursor_col, frame);
}

fn slice_horizontal_input_window(value: &str, cursor: usize, max_width: usize) -> (String, usize) {
    if max_width == 0 {
        return (String::new(), 0);
    }
    let cursor_byte = value.floor_char_boundary(cursor.min(value.len()));
    let cursor_col = value[..cursor_byte].width();
    let scroll_x = cursor_col.saturating_sub(max_width.saturating_sub(1));

    let mut col = 0usize;
    let mut start_col = None;
    let mut visible_width = 0usize;
    let mut visible = String::new();
    for ch in value.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if start_col.is_none() {
            if col < scroll_x {
                col += ch_width;
                continue;
            }
            start_col = Some(col);
        }
        if visible_width + ch_width > max_width {
            break;
        }
        visible.push(ch);
        visible_width += ch_width;
        col += ch_width;
    }

    let rel_cursor = start_col.map_or(0, |origin| cursor_col.saturating_sub(origin));
    (visible, rel_cursor)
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
            cursor: view.cursor,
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
                .map(|entry| crate::sanitize_body_line(&entry.name).width())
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

#[derive(Clone, Copy)]
struct InfoView<'a> {
    title: &'a str,
    body: &'a str,
    streaming: bool,
    scroll: &'a TopScrollState,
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

struct RenderedInspector {
    lines: Vec<Line<'static>>,
    row_spans: Vec<(usize, usize, usize)>,
}

fn render_inspector_overlay(
    app: &App,
    state: &InspectorState,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let rendered =
        build_inspector_lines(app, state, ctx, chrome.spinner, chrome.ascii, content_width);
    let total_lines = rendered.lines.len();
    let visible_lines = usize::from(area.height.saturating_sub(2));
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);

    if state.follow_selection.replace(false)
        && visible_lines > 0
        && let Some(selected_idx) = state.selected_index()
        && let Some(&(_, start_line, end_line)) = rendered
            .row_spans
            .iter()
            .find(|(idx, _, _)| *idx == selected_idx)
    {
        let mut scroll = usize::from(state.scroll.offset().min(max_scroll_u16));
        if start_line < scroll {
            scroll = start_line;
        } else if end_line > scroll + visible_lines {
            if end_line - start_line <= visible_lines {
                scroll = end_line - visible_lines;
            } else {
                scroll = start_line;
            }
        }
        state
            .scroll
            .set_offset(u16::try_from(scroll.min(max_scroll)).unwrap_or(u16::MAX));
    }

    let footer = format_inspector_footer(state, chrome.ascii);
    render_scrollable_overlay(
        ScrollableOverlay {
            title: &state.title,
            lines: rendered.lines,
            scroll: &state.scroll,
            ctx,
            ascii: chrome.ascii,
        },
        |_scrollable| footer,
        frame,
        area,
    );

    if visible_lines > 0 && area.width > 2 {
        let clamped_scroll = usize::from(state.scroll.offset());
        let inner = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
        for (item_idx, header_line, _) in rendered.row_spans {
            if header_line >= clamped_scroll && header_line < clamped_scroll + visible_lines {
                let row_offset = header_line - clamped_scroll;
                hits.push_row_span(
                    inner,
                    row_offset,
                    0,
                    usize::from(inner.width),
                    HitTarget::OverlayListRow(item_idx),
                );
            }
        }
    }
}

fn format_inspector_footer(state: &InspectorState, ascii: bool) -> String {
    let sep = hint_separator(ascii);
    let mut parts: Vec<String> = Vec::new();
    if state.items.len() > 1 {
        let nav_key = if ascii { "Up/Down" } else { "↑/↓" };
        parts.push(format!("{nav_key} select"));
    }
    if let Some(selected) = state.selected_item() {
        if !selected.details.is_empty() {
            let verb = if state.is_expanded(&selected.id) {
                "collapse"
            } else {
                "expand"
            };
            parts.push(format!("Enter {verb}"));
        }
        if selected.status != InspectorStatus::Pending {
            for action in &selected.actions {
                parts.push(format!("{} {}", action.key_label, action.label));
            }
        }
    }
    for action in &state.global_actions {
        if action.id == "copy" && state.items.is_empty() {
            continue;
        }
        parts.push(format!("{} {}", action.key_label, action.label));
    }
    parts.push("Esc close".to_owned());
    parts.join(sep)
}

struct ScrollableOverlay<'a> {
    title: &'a str,
    lines: Vec<Line<'static>>,
    scroll: &'a TopScrollState,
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
    let visible_u16 = u16::try_from(visible_lines).unwrap_or(u16::MAX);
    let clamped_scroll = scroll.record_viewport(visible_u16, max_scroll_u16);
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
    pending: &'a str,
    warn: &'a str,
    inactive: &'a str,
    ascii: bool,
}

fn build_inspector_lines(
    app: &App,
    state: &InspectorState,
    ctx: RenderCtx<'_>,
    spinner: &str,
    ascii: bool,
    content_width: u16,
) -> RenderedInspector {
    let cfg_glyphs = &app.tui_config().glyphs;
    let pending_fallback = if ascii { "~" } else { "↻" };
    let glyphs = StatusGlyphs {
        ok: cfg_glyphs.tool_ok.as_str(),
        error: cfg_glyphs.tool_error.as_str(),
        pending: if spinner.is_empty() {
            pending_fallback
        } else {
            spinner
        },
        warn: if ascii { "!" } else { "⚠" },
        inactive: if ascii { "*" } else { "·" },
        ascii,
    };
    let max_w = usize::from(content_width);
    let mut lines = Vec::new();
    let mut row_spans = Vec::new();

    if let Some((banner_status, banner_text)) = &state.banner {
        let (icon, icon_style) = inspector_status_icon(*banner_status, &glyphs, ctx);
        lines.push(fit_status_row(
            &StatusRow {
                indent: "",
                icon,
                icon_style,
                name: banner_text,
                name_style: ctx.theme.overlay.title,
                version: None,
                detail: "",
                detail_style: ctx.theme.chrome.muted,
            },
            max_w,
            ascii,
        ));
    }

    if state.items.is_empty() {
        if state.banner.is_none() {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&state.empty_label, max_w, ascii),
                ctx.theme.chrome.muted,
            )));
        }
        return RenderedInspector { lines, row_spans };
    }

    let selected_idx = state.selected_index();
    for (idx, item) in state.items.iter().enumerate() {
        let is_selected = selected_idx == Some(idx);
        let is_expanded = !item.details.is_empty() && state.is_expanded(&item.id);
        let start_line = lines.len();
        lines.push(render_inspector_item_row(
            item,
            is_selected,
            is_expanded,
            &glyphs,
            ctx,
            max_w,
        ));
        if is_expanded {
            push_inspector_detail_lines(item, ctx, max_w, ascii, &mut lines);
        }
        row_spans.push((idx, start_line, lines.len()));
    }

    RenderedInspector { lines, row_spans }
}

fn inspector_status_icon<'a>(
    status: InspectorStatus,
    glyphs: &'a StatusGlyphs<'a>,
    ctx: RenderCtx<'_>,
) -> (&'a str, Style) {
    match status {
        InspectorStatus::Ok => (glyphs.ok, ctx.theme.tool.ok),
        InspectorStatus::Warn => (glyphs.warn, ctx.theme.tool.running),
        InspectorStatus::Error => (glyphs.error, ctx.theme.tool.error),
        InspectorStatus::Inactive => (glyphs.inactive, ctx.theme.chrome.muted),
        InspectorStatus::Pending => (glyphs.pending, ctx.theme.tool.running),
    }
}

fn render_inspector_item_row(
    item: &InspectorItem,
    is_selected: bool,
    is_expanded: bool,
    glyphs: &StatusGlyphs<'_>,
    ctx: RenderCtx<'_>,
    max_w: usize,
) -> Line<'static> {
    let gutter = if is_selected {
        if glyphs.ascii { "> " } else { "› " }
    } else {
        "  "
    };
    let depth_indent = "  ".repeat(usize::from(item.depth));
    let chevron = if item.details.is_empty() {
        "  "
    } else if is_expanded {
        if glyphs.ascii { "v " } else { "▾ " }
    } else if glyphs.ascii {
        "> "
    } else {
        "▸ "
    };
    let indent = format!("{gutter}{depth_indent}{chevron}");
    let (icon, icon_style) = inspector_status_icon(item.status, glyphs, ctx);

    let (name_style, detail_style) = if is_selected {
        (ctx.theme.overlay.selected, ctx.theme.overlay.selected)
    } else {
        match item.status {
            InspectorStatus::Error => (ctx.theme.tool.error, ctx.theme.tool.error),
            InspectorStatus::Pending => (ctx.theme.overlay.title, ctx.theme.tool.running),
            InspectorStatus::Warn if item.depth > 0 => {
                (ctx.theme.tool.running, ctx.theme.chrome.muted)
            }
            InspectorStatus::Inactive => (ctx.theme.overlay.item, ctx.theme.chrome.muted),
            InspectorStatus::Ok | InspectorStatus::Warn => {
                let name = if item.depth == 0 {
                    ctx.theme.overlay.title
                } else {
                    ctx.theme.overlay.item
                };
                (name, ctx.theme.chrome.muted)
            }
        }
    };

    fit_status_row(
        &StatusRow {
            indent: &indent,
            icon,
            icon_style,
            name: &item.name,
            name_style,
            version: item.tag.as_deref(),
            detail: &item.summary,
            detail_style,
        },
        max_w,
        glyphs.ascii,
    )
}

fn push_inspector_detail_lines(
    item: &InspectorItem,
    ctx: RenderCtx<'_>,
    max_w: usize,
    ascii: bool,
    lines: &mut Vec<Line<'static>>,
) {
    let guide_indent = format!("    {}", "  ".repeat(usize::from(item.depth)));
    let guide = if ascii { "| " } else { "│ " };
    let prefix_w = guide_indent.width() + guide.width();
    let body_width = max_w.saturating_sub(prefix_w).max(1);
    let text_style = match item.status {
        InspectorStatus::Error => ctx.theme.tool.error,
        InspectorStatus::Warn => ctx.theme.overlay.item,
        InspectorStatus::Ok | InspectorStatus::Inactive | InspectorStatus::Pending => {
            ctx.theme.chrome.muted
        }
    };

    let raw_lines: Vec<Line<'static>> = item
        .details
        .iter()
        .map(|detail| {
            Line::from(Span::styled(
                crate::sanitize_body_line(detail).into_owned(),
                text_style,
            ))
        })
        .collect();
    let wrapped = wrap_lines(&raw_lines, body_width);
    for wrapped_line in wrapped {
        let mut spans = vec![
            Span::raw(guide_indent.clone()),
            Span::styled(guide, ctx.theme.chrome.muted),
        ];
        spans.extend(wrapped_line.spans);
        lines.push(Line::from(spans));
    }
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

    let name = crate::sanitize_body_line(row.name);
    let name_w = name.width();
    if name_w >= remaining {
        spans.push(Span::styled(
            truncate_to_width(&name, remaining, ascii),
            row.name_style,
        ));
        return Line::from(spans);
    }
    spans.push(Span::styled(name.into_owned(), row.name_style));
    remaining -= name_w;

    if let Some(version) = row.version {
        let version_text = format!(" {}", crate::sanitize_body_line(version));
        let version_w = version_text.width();
        if version_w <= remaining {
            spans.push(Span::styled(version_text, row.detail_style));
            remaining -= version_w;
        }
    }

    let detail = crate::sanitize_body_line(row.detail);
    if !detail.is_empty() && remaining > 2 {
        remaining -= 2;
        spans.push(Span::styled(
            format!("  {}", truncate_to_width(&detail, remaining, ascii)),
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
    let wrapped = wrap_markdown_lines(&rendered, usize::from(content_width));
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
    cursor: usize,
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

    let icon_w = search_icon_prefix(spec.search_icon).width();
    let cursor_col = line_cursor_col(icon_w, spec.query, spec.cursor);
    place_line_cursor(inner, cursor_col, frame);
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
    let title = crate::sanitize_body_line(title);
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
        format!(" {} ", truncate_to_width(&title, max_width - 2, ascii))
    } else {
        truncate_to_width(&title, max_width, ascii)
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
    use ox_core::plugin::{PluginLifecycleEvent, ToolDefinition};
    use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    use serde_json::json;
    use unicode_width::UnicodeWidthStr as _;

    use super::{OverlayChrome, fit_palette_row, overlay_height, render_overlay};
    use crate::app::{App, PluginLoadKind};
    use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget, PermissionChoice};
    use crate::render::hit_map::{HitMap, HitTarget};
    use crate::render::statusline::parse_ansi_lines;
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

        loaded.scroll(4, false);
        let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
        assert!(text.contains("c copy"));
        assert!(text.contains("↑↓ 5-16/29"));
        assert!(!text.contains("Line 1\n"));
        assert!(text.contains("Line 3"));

        loaded.scroll(500, false);
        let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
        assert!(text.contains("↑ 18-29/29"));
        let clamped = match &loaded {
            Overlay::Info { scroll, .. } => scroll.offset(),
            _ => unreachable!(),
        };
        assert!(clamped < 500);
        loaded.scroll(1, true);
        assert!(matches!(&loaded, Overlay::Info { scroll, .. } if scroll.offset() == clamped - 1));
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
            width: 24,
            theme: &theme,
            expanded: false,
        };
        let chrome = OverlayChrome {
            search_icon: "?",
            spinner: "⠋",
            ascii: false,
        };

        let permission = Overlay::permission("Permission Required", "Allow `bash`?", false, None);
        let wide_h = overlay_height(&app, &permission, wide_ctx, 20, false);
        let narrow_h = overlay_height(&app, &permission, narrow_ctx, 20, false);
        assert_eq!(wide_h, 5);
        assert!(
            narrow_h > wide_h,
            "narrow width should wrap permission buttons onto an extra row"
        );

        let mut terminal = Terminal::new(TestBackend::new(24, narrow_h)).expect("test terminal");
        let mut hits = HitMap::default();
        terminal
            .draw(|frame| {
                render_overlay(
                    &app,
                    &permission,
                    narrow_ctx,
                    chrome,
                    frame,
                    Rect::new(0, 0, 24, narrow_h),
                    &mut hits,
                );
            })
            .expect("draw wrapped permission overlay");
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("[y] Allow once"));
        assert!(text.contains("[n] Deny"));

        let allow_row = text
            .lines()
            .position(|line| line.contains("[y] Allow once"))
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
            Some(HitTarget::PermissionButton(PermissionChoice::AllowOnce))
        );
        assert_eq!(
            hits.hit_test(3, u16::try_from(deny_row).expect("row fits in u16"),),
            Some(HitTarget::PermissionButton(PermissionChoice::DenyOnce))
        );
    }

    async fn connect_test_plugin(
        name: &str,
        version: &str,
        tools: Vec<ox_core::plugin::ToolDefinition>,
        services: Vec<ox_protocol::plugin::PluginServiceStatus>,
    ) -> std::sync::Arc<ox_core::plugin::PluginClient> {
        let manifest = ox_core::plugin::PluginManifest {
            tools,
            services,
            ..ox_core::plugin::PluginManifest::new(name, version)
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
            reason: "spawn failed\ncheck binary permissions".into(),
        });
        app.open_plugin_status_overlay();

        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 84,
            theme: &theme,
            expanded: false,
        };
        let overlay = app.overlay().expect("inspector overlay").clone();
        let h = overlay_height(&app, &overlay, ctx, 24, false);
        assert!(h >= 8, "expected height >= 8, got {h}");

        let text = draw_overlay_text(&app, &overlay, ctx, 84, h);
        assert!(text.contains("Plugins"));
        assert!(text.contains("⠋ Reloading plugins..."));
        assert!(text.contains("tools v1.2.0  1 tool"));
        assert!(text.contains("bridge v0.4.0  ready"));
        assert!(text.contains("docs  3 tools"));
        assert!(text.contains("search  slow index"));
        assert!(text.contains("remote  connection refused"));
        assert!(text.contains("broken  unavailable: spawn failed"));
        assert!(text.contains("statusline  active"));
        assert!(text.contains("r restart"));
        assert!(text.contains("R reload all"));
        assert!(text.contains("Esc close"));

        let mut expanded_overlay = overlay;
        if let Overlay::Inspector(ref mut state) = expanded_overlay {
            assert!(state.select_index(5));
            assert!(state.toggle_expand_selected());
        }
        let expanded_h = overlay_height(&app, &expanded_overlay, ctx, 24, false);
        let expanded_text = draw_overlay_text(&app, &expanded_overlay, ctx, 84, expanded_h);
        assert!(expanded_text.contains("check binary permissions"));
        assert!(expanded_text.contains("Enter collapse"));

        _ = draw_overlay_text(&app, &expanded_overlay, ctx, 84, 6);
        expanded_overlay.scroll(2, false);
        let scrolled = draw_overlay_text(&app, &expanded_overlay, ctx, 84, 6);
        assert!(scrolled.contains("↑↓ 3-6/"));
        assert!(!scrolled.contains("Reloading plugins..."));
    }

    #[test]
    fn slice_horizontal_input_window_handles_wide_chars_at_narrow_width() {
        let (visible, cursor_col) = super::slice_horizontal_input_window("中", "中".len(), 2);
        assert_eq!(visible, "");
        assert_eq!(cursor_col, 0);

        let (visible, cursor_col) = super::slice_horizontal_input_window("中a", "中a".len(), 2);
        assert_eq!(visible, "a");
        assert_eq!(cursor_col, 1);

        let (visible, cursor_col) = super::slice_horizontal_input_window("中文", "中文".len(), 4);
        assert_eq!(visible, "文");
        assert_eq!(cursor_col, 2);
    }

    #[test]
    fn fit_status_row_styles_detail_separator_with_detail_style() {
        let selected = Theme::default().overlay.selected;
        let row = super::StatusRow {
            indent: "> ",
            icon: "!",
            icon_style: Style::default(),
            name: "plugins",
            name_style: selected,
            version: None,
            detail: "1 plugin degraded",
            detail_style: selected,
        };

        let line = super::fit_status_row(&row, 60, false);
        let detail_span = line
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "  1 plugin degraded")
            .expect("separator and detail should be rendered in one styled span");
        assert_eq!(detail_span.style.fg, selected.fg);
        assert_eq!(detail_span.style.bg, selected.bg);
        assert_eq!(detail_span.style.add_modifier, selected.add_modifier);
        assert!(
            !line
                .spans
                .iter()
                .any(|span| span.content.as_ref() == "  " && span.style != selected),
            "separator between name and detail must not be an unstyled gap: {:?}",
            line.spans
        );
    }
}
