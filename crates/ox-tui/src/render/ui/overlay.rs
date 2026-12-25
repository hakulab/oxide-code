//! Inline overlay and command palette rendering.

mod lists;
mod prompts;
mod scrollable;

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding};
use unicode_width::UnicodeWidthStr as _;

use self::lists::{
    InputOverlayView, ListView, help_detail_lines, render_help_overlay, render_input_overlay,
    render_palette_overlay, render_select_overlay, searchable_list_height,
};
use self::prompts::{
    ConfirmView, PermissionView, confirm_button_rows, confirm_message_lines,
    permission_button_rows, render_confirm_overlay, render_permission_overlay,
};
use self::scrollable::{
    InfoView, build_inspector_lines, info_body_lines, render_info_overlay,
    render_inspector_overlay, scrollable_overlay_height,
};
use super::primitives::{ScrollSummary, bordered_block};
use crate::app::App;
use crate::input::dismiss::DismissPolicy;
use crate::input::overlay::Overlay;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::theme::RenderCtx;

const MIN_CONFIRM_BODY_LINES: u16 = 4;
const OVERLAY_HORIZONTAL_PADDING: u16 = 1;
const OVERLAY_HORIZONTAL_CHROME: u16 = 2 + OVERLAY_HORIZONTAL_PADDING * 2;

#[derive(Clone, Copy)]
pub(super) struct OverlayChrome<'a> {
    pub(super) search_icon: &'a str,
    pub(super) spinner: &'a str,
    pub(super) dismiss: DismissPolicy,
    pub(super) ascii: bool,
}

pub(super) fn overlay_height(
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    max_height: u16,
    ascii: bool,
) -> u16 {
    match overlay {
        Overlay::Select {
            details,
            filterable,
            ..
        } => searchable_list_height(
            overlay.filtered_items().len(),
            details.len(),
            *filterable,
            max_height,
        ),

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
            let max_body = prompt_max_body_rows(fixed_rows, max_height);
            let message_rows = confirm_message_lines(
                message,
                None,
                content_width,
                usize::from(max_body),
                ctx,
                ascii,
            )
            .len();
            prompt_overlay_height(message_rows, fixed_rows, max_height)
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
            let max_body = prompt_max_body_rows(fixed_rows, max_height);
            let message_rows = confirm_message_lines(
                message,
                arguments.as_deref(),
                content_width,
                usize::from(max_body),
                ctx,
                ascii,
            )
            .len();
            prompt_overlay_height(message_rows, fixed_rows, max_height)
        }

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => searchable_list_height(
            overlay.filtered_palette_entries().len(),
            0,
            true,
            max_height,
        ),

        Overlay::Help { list, .. } => {
            let entries = overlay.filtered_help_entries();
            let content_width = usize::from(ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME));
            let detail_count = entries
                .get(list.selected.min(entries.len().saturating_sub(1)))
                .copied()
                .map_or(0, |entry| {
                    help_detail_lines(entry, content_width, ctx, ascii).len()
                });
            searchable_list_height(entries.len(), detail_count, true, max_height)
        }

        Overlay::Info {
            body, streaming, ..
        } => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let lines = info_body_lines(body, *streaming, "", content_width, ctx, ascii).len();
            scrollable_overlay_height(lines, max_height)
        }

        Overlay::Inspector(state) => {
            let content_width = ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
            let rendered = build_inspector_lines(app, state, ctx, "", ascii, content_width);
            scrollable_overlay_height(rendered.lines.len(), max_height)
        }
    }
}

fn prompt_overlay_height(message_lines: usize, fixed_rows: u16, max_height: u16) -> u16 {
    let max_body = prompt_max_body_rows(fixed_rows, max_height);
    let body_rows = u16::try_from(message_lines)
        .unwrap_or(max_body)
        .clamp(1, max_body);
    body_rows.saturating_add(fixed_rows)
}

fn prompt_max_body_rows(fixed_rows: u16, max_height: u16) -> u16 {
    max_height
        .saturating_sub(fixed_rows)
        .max(MIN_CONFIRM_BODY_LINES)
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
            filterable,
        } => {
            let items = overlay.filtered_items();
            let view = ListView {
                title,
                query: &list.query,
                cursor: list.cursor,
                selected: list.selected,
                items: &items,
                details,
                filterable: *filterable,
            };
            render_select_overlay(view, ctx, chrome, frame, area, hits);
        }

        Overlay::Confirm { .. } | Overlay::Permission { .. } => {
            render_prompt_overlay(app, overlay, ctx, chrome, frame, area, hits);
        }

        Overlay::Input {
            title,
            value,
            cursor,
        } => {
            let view = InputOverlayView {
                title,
                value,
                cursor: *cursor,
            };
            render_input_overlay(view, ctx, chrome, frame, area, hits);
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
                filterable: true,
            };
            render_palette_overlay(view, ctx, chrome, frame, area, hits);
        }

        Overlay::Help { title, list } => {
            let entries = overlay.filtered_help_entries();
            let view = ListView {
                title,
                query: &list.query,
                cursor: list.cursor,
                selected: list.selected,
                items: &entries,
                details: &[],
                filterable: true,
            };
            render_help_overlay(view, ctx, chrome, frame, area, hits);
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
            render_info_overlay(view, ctx, chrome, frame, area, hits);
        }

        Overlay::Inspector(state) => {
            render_inspector_overlay(app, state, ctx, chrome, frame, area, hits);
        }
    }
}

fn render_prompt_overlay(
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let guarded = app.is_permission_guard_active(app.task_clock_now());
    match overlay {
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
                guarded,
            };
            render_confirm_overlay(view, ctx, chrome, frame, area, hits);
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
                guarded,
            };
            render_permission_overlay(view, ctx, chrome, frame, area, hits);
        }

        _ => {}
    }
}

pub(super) fn list_position_indicator(
    selected: usize,
    range: Range<usize>,
    total: usize,
    ascii: bool,
) -> Option<String> {
    if total == 0 {
        return None;
    }
    let pos = selected.min(total - 1) + 1;
    let has_above = range.start > 0;
    let has_below = range.end < total;
    if !has_above && !has_below {
        return Some(format!(" {pos}/{total} "));
    }
    let arrows = match (has_above, has_below) {
        (true, true) => {
            if ascii {
                "^v"
            } else {
                "↑↓"
            }
        }
        (true, false) => {
            if ascii {
                "^"
            } else {
                "↑"
            }
        }
        (false, true) => {
            if ascii {
                "v"
            } else {
                "↓"
            }
        }
        (false, false) => "",
    };
    Some(format!(" {arrows} {pos}/{total} "))
}

pub(super) fn apply_overlay_footer<'a>(
    mut block: Block<'a>,
    hint_body: &str,
    indicator: Option<&str>,
    border_budget: usize,
    style: Style,
    ascii: bool,
) -> Block<'a> {
    let hint = (!hint_body.is_empty()).then(|| format!(" {hint_body} "));
    if let Some(indicator) = indicator {
        let hint_budget = border_budget.saturating_sub(indicator.width());
        if let Some(hint) = hint.as_deref()
            && hint_budget >= 4
        {
            block = block.title_bottom(Line::from(Span::styled(
                truncate_to_width(hint, hint_budget, ascii),
                style,
            )));
        }
        if indicator.width() <= border_budget {
            block = block.title_bottom(
                Line::from(Span::styled(indicator.to_owned(), style)).right_aligned(),
            );
        }
    } else if let Some(hint) = hint.as_deref()
        && border_budget > 0
    {
        block = block.title_bottom(Line::from(Span::styled(
            truncate_to_width(hint, border_budget, ascii),
            style,
        )));
    }
    block
}

fn scroll_position_indicator(
    clamped_scroll: u16,
    max_scroll: u16,
    visible_lines: usize,
    total_lines: usize,
    ascii: bool,
) -> String {
    let summary = ScrollSummary {
        first_row: usize::from(clamped_scroll) + 1,
        last_row: (usize::from(clamped_scroll) + visible_lines).min(total_lines),
        total_rows: total_lines,
    };
    let arrows = if clamped_scroll == 0 {
        if ascii { "v" } else { "↓" }
    } else if clamped_scroll >= max_scroll {
        if ascii { "^" } else { "↑" }
    } else if ascii {
        "^v"
    } else {
        "↑↓"
    };
    let range = summary.format_range();
    format!(" {arrows} {range} ")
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
    overlay_block_padded(title, border_style, ascii, 0)
}

fn overlay_block_padded<'a>(
    title: String,
    border_style: Style,
    ascii: bool,
    padding_y: u16,
) -> Block<'a> {
    bordered_block(Borders::ALL, true, border_style, ascii, 0)
        .padding(Padding::symmetric(OVERLAY_HORIZONTAL_PADDING, padding_y))
        .title(title)
}

#[cfg(test)]
mod tests;
