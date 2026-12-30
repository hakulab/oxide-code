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
    PreparedConfirm, PreparedPermission, confirm_button_rows, confirm_message_lines,
    permission_button_rows, render_confirm_overlay, render_permission_overlay,
};
use self::scrollable::{
    PreparedInfo, RenderedInspector, build_inspector_lines, info_body_lines, render_info_overlay,
    render_inspector_overlay, scrollable_overlay_height,
};
use super::primitives::{ScrollSummary, bordered_block};
use crate::app::{App, TopScrollState};
use crate::input::dismiss::DismissPolicy;
use crate::input::inspector::InspectorState;
use crate::input::overlay::{FilterableList, HelpEntry, Overlay, PaletteEntry, PermissionChoice};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::theme::RenderCtx;

const MIN_CONFIRM_BODY_LINES: u16 = 4;
const MAX_PERMISSION_OVERLAY_HEIGHT: u16 = 18;
const PERMISSION_MAX_HEIGHT_NUM: u16 = 3;
const PERMISSION_MAX_HEIGHT_DEN: u16 = 5;
const OVERLAY_HORIZONTAL_PADDING: u16 = 1;
const OVERLAY_HORIZONTAL_CHROME: u16 = 2 + OVERLAY_HORIZONTAL_PADDING * 2;

#[derive(Clone, Copy)]
pub(super) struct OverlayChrome<'a> {
    pub(super) search_icon: &'a str,
    pub(super) spinner: &'a str,
    pub(super) dismiss: DismissPolicy,
    pub(super) ascii: bool,
}

pub(super) struct PreparedOverlay<'a> {
    height: u16,
    ctx: RenderCtx<'a>,
    chrome: OverlayChrome<'a>,
    kind: PreparedOverlayKind<'a>,
}

enum PreparedOverlayKind<'a> {
    Select {
        title: &'a str,
        query: &'a str,
        cursor: usize,
        selected: usize,
        items: Vec<&'a str>,
        details: &'a [String],
        filterable: bool,
        extra_hint: Option<&'static str>,
    },
    Confirm(PreparedConfirm<'a>),
    Permission(PreparedPermission<'a>),
    Input(InputOverlayView<'a>),
    Palette {
        title: &'a str,
        query: &'a str,
        cursor: usize,
        selected: usize,
        items: Vec<&'a PaletteEntry>,
    },
    Help {
        title: &'a str,
        query: &'a str,
        cursor: usize,
        selected: usize,
        items: Vec<&'a HelpEntry>,
        details: Vec<Line<'static>>,
    },
    Info(PreparedInfo<'a>),
    Inspector {
        state: &'a InspectorState,
        rendered: RenderedInspector,
    },
}

impl PreparedOverlay<'_> {
    pub(super) const fn height(&self) -> u16 {
        self.height
    }

    pub(super) fn render(self, frame: &mut Frame, area: Rect, hits: &mut HitMap) {
        hits.push(area, HitTarget::OverlaySurface);
        let ctx = self.ctx;
        let chrome = self.chrome;
        match self.kind {
            PreparedOverlayKind::Select {
                title,
                query,
                cursor,
                selected,
                items,
                details,
                filterable,
                extra_hint,
            } => {
                let view = ListView {
                    title,
                    query,
                    cursor,
                    selected,
                    items: &items,
                    details,
                    filterable,
                };
                render_select_overlay(view, extra_hint, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Confirm(confirm) => {
                render_confirm_overlay(confirm, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Permission(permission) => {
                render_permission_overlay(permission, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Input(view) => {
                render_input_overlay(view, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Palette {
                title,
                query,
                cursor,
                selected,
                items,
            } => {
                let view = ListView {
                    title,
                    query,
                    cursor,
                    selected,
                    items: &items,
                    details: &[],
                    filterable: true,
                };
                render_palette_overlay(view, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Help {
                title,
                query,
                cursor,
                selected,
                items,
                details,
            } => {
                let view = ListView {
                    title,
                    query,
                    cursor,
                    selected,
                    items: &items,
                    details: &[],
                    filterable: true,
                };
                render_help_overlay(view, &details, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Info(info) => {
                render_info_overlay(info, ctx, chrome, frame, area, hits);
            }

            PreparedOverlayKind::Inspector { state, rendered } => {
                render_inspector_overlay(state, rendered, ctx, chrome, frame, area, hits);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct OverlayPrepareCtx<'a> {
    app: &'a App,
    ctx: RenderCtx<'a>,
    chrome: OverlayChrome<'a>,
    content_width: u16,
    max_height: u16,
}

pub(super) fn prepare_overlay<'a>(
    app: &'a App,
    overlay: &'a Overlay,
    ctx: RenderCtx<'a>,
    chrome: OverlayChrome<'a>,
    max_height: u16,
) -> PreparedOverlay<'a> {
    let prep = OverlayPrepareCtx {
        app,
        ctx,
        chrome,
        content_width: ctx.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME),
        max_height,
    };

    let (height, kind) = match overlay {
        Overlay::Select {
            title,
            list,
            details,
            filterable,
        } => prepare_select_overlay(
            prep,
            title,
            list,
            overlay.filtered_items(),
            details,
            *filterable,
        ),

        Overlay::Input {
            title,
            value,
            cursor,
        } => (
            3,
            PreparedOverlayKind::Input(InputOverlayView {
                title,
                value,
                cursor: *cursor,
            }),
        ),

        Overlay::Palette { title, list } => {
            prepare_palette_overlay(prep, title, list, overlay.filtered_palette_entries())
        }

        Overlay::Help { title, list, .. } => {
            prepare_help_overlay(prep, title, list, overlay.filtered_help_entries())
        }

        Overlay::Confirm {
            title,
            message,
            selected,
            confirm_label,
            cancel_label,
            scroll,
        } => prepare_confirm_overlay(
            prep,
            title,
            message,
            *selected,
            (confirm_label, cancel_label),
            scroll,
        ),

        Overlay::Permission {
            title,
            message,
            arguments,
            session_rule,
            allow_session,
            selected,
            scroll,
        } => prepare_permission_overlay(
            prep,
            title,
            (message, arguments.as_deref()),
            (session_rule.as_deref(), *allow_session),
            *selected,
            scroll,
        ),

        Overlay::Info {
            title,
            body,
            streaming,
            scroll,
        } => prepare_info_overlay(prep, title, body, *streaming, scroll),

        Overlay::Inspector(state) => prepare_inspector_overlay(prep, state),
    };

    PreparedOverlay {
        height,
        ctx,
        chrome,
        kind,
    }
}

fn prepare_select_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    title: &'a str,
    list: &'a FilterableList<String>,
    items: Vec<&'a str>,
    details: &'a [String],
    filterable: bool,
) -> (u16, PreparedOverlayKind<'a>) {
    let height = searchable_list_height(items.len(), details.len(), filterable, prep.max_height);
    (
        height,
        PreparedOverlayKind::Select {
            title,
            query: &list.query,
            cursor: list.cursor,
            selected: list.selected,
            items,
            details,
            filterable,
            extra_hint: prep.app.is_reverse_search_overlay().then_some("Tab scope"),
        },
    )
}

fn prepare_palette_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    title: &'a str,
    list: &'a FilterableList<PaletteEntry>,
    items: Vec<&'a PaletteEntry>,
) -> (u16, PreparedOverlayKind<'a>) {
    let height = searchable_list_height(items.len(), 0, true, prep.max_height);
    (
        height,
        PreparedOverlayKind::Palette {
            title,
            query: &list.query,
            cursor: list.cursor,
            selected: list.selected,
            items,
        },
    )
}

fn prepare_help_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    title: &'a str,
    list: &'a FilterableList<HelpEntry>,
    items: Vec<&'a HelpEntry>,
) -> (u16, PreparedOverlayKind<'a>) {
    let details = items
        .get(list.selected.min(items.len().saturating_sub(1)))
        .copied()
        .map(|entry| {
            help_detail_lines(
                entry,
                usize::from(prep.content_width),
                prep.ctx,
                prep.chrome.ascii,
            )
        })
        .unwrap_or_default();
    let height = searchable_list_height(items.len(), details.len(), true, prep.max_height);
    (
        height,
        PreparedOverlayKind::Help {
            title,
            query: &list.query,
            cursor: list.cursor,
            selected: list.selected,
            items,
            details,
        },
    )
}

fn prepare_confirm_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    title: &'a str,
    message: &str,
    selected: bool,
    labels: (&str, &str),
    scroll: &'a TopScrollState,
) -> (u16, PreparedOverlayKind<'a>) {
    let guarded = prep
        .app
        .is_permission_guard_active(prep.app.task_clock_now());
    let button_rows = confirm_button_rows(labels.0, labels.1, prep.content_width);
    let button_row_count = u16::try_from(button_rows.len()).unwrap_or(1);
    let fixed_rows = 3_u16.saturating_add(button_row_count);
    let max_body = prompt_max_body_rows(fixed_rows, prep.max_height);
    let message_lines = confirm_message_lines(
        message,
        None,
        prep.content_width,
        usize::from(max_body),
        prep.ctx,
        prep.chrome.ascii,
    );
    let height = prompt_overlay_height(message_lines.len(), fixed_rows, prep.max_height);
    (
        height,
        PreparedOverlayKind::Confirm(PreparedConfirm {
            title,
            message_lines,
            selected,
            button_rows,
            scroll,
            guarded,
        }),
    )
}

fn prepare_permission_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    title: &'a str,
    body: (&str, Option<&str>),
    session: (Option<&'a str>, bool),
    selected: PermissionChoice,
    scroll: &'a TopScrollState,
) -> (u16, PreparedOverlayKind<'a>) {
    let (message, arguments) = body;
    let (session_rule, allow_session) = session;
    let guarded = prep
        .app
        .is_permission_guard_active(prep.app.task_clock_now());
    let rule_rows: u16 = if session_rule.is_some() { 2 } else { 0 };
    let button_rows = permission_button_rows(allow_session, prep.content_width);
    let button_row_count = u16::try_from(button_rows.len()).unwrap_or(1);
    let fixed_rows = rule_rows.saturating_add(3).saturating_add(button_row_count);
    let capped_max = permission_max_height(fixed_rows, prep.max_height);
    let max_body = prompt_max_body_rows(fixed_rows, capped_max);
    let message_lines = confirm_message_lines(
        message,
        arguments,
        prep.content_width,
        usize::from(max_body),
        prep.ctx,
        prep.chrome.ascii,
    );
    let height = prompt_overlay_height(message_lines.len(), fixed_rows, capped_max);
    (
        height,
        PreparedOverlayKind::Permission(PreparedPermission {
            title,
            message_lines,
            session_rule,
            allow_session,
            selected,
            button_rows,
            scroll,
            guarded,
        }),
    )
}

fn prepare_info_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    title: &'a str,
    body: &str,
    streaming: bool,
    scroll: &'a TopScrollState,
) -> (u16, PreparedOverlayKind<'a>) {
    let lines = info_body_lines(
        body,
        streaming,
        prep.chrome.spinner,
        prep.content_width,
        prep.ctx,
        prep.chrome.ascii,
    );
    let height = scrollable_overlay_height(lines.len(), prep.max_height);
    (
        height,
        PreparedOverlayKind::Info(PreparedInfo {
            title,
            body_empty: body.is_empty(),
            streaming,
            scroll,
            lines,
        }),
    )
}

fn prepare_inspector_overlay<'a>(
    prep: OverlayPrepareCtx<'_>,
    state: &'a InspectorState,
) -> (u16, PreparedOverlayKind<'a>) {
    let rendered = build_inspector_lines(
        prep.app,
        state,
        prep.ctx,
        prep.chrome.spinner,
        prep.chrome.ascii,
        prep.content_width,
    );
    let height = scrollable_overlay_height(rendered.lines.len(), prep.max_height);
    (height, PreparedOverlayKind::Inspector { state, rendered })
}

fn permission_max_height(fixed_rows: u16, max_height: u16) -> u16 {
    let scaled = max_height.saturating_mul(PERMISSION_MAX_HEIGHT_NUM) / PERMISSION_MAX_HEIGHT_DEN;
    scaled
        .min(MAX_PERMISSION_OVERLAY_HEIGHT)
        .max(fixed_rows.saturating_add(MIN_CONFIRM_BODY_LINES))
        .min(max_height)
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

fn list_position_indicator(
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

fn apply_overlay_footer<'a>(
    mut block: Block<'a>,
    hint_body: &str,
    indicator: Option<&str>,
    border_budget: usize,
    hint_style: Style,
    indicator_style: Style,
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
                hint_style,
            )));
        }
        if indicator.width() <= border_budget {
            block = block.title_bottom(
                Line::from(Span::styled(indicator.to_owned(), indicator_style)).right_aligned(),
            );
        }
    } else if let Some(hint) = hint.as_deref()
        && border_budget > 0
    {
        block = block.title_bottom(Line::from(Span::styled(
            truncate_to_width(hint, border_budget, ascii),
            hint_style,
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
