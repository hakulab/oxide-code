//! Pure Ratatui rendering for [`App`].

mod completion;
mod diff_pane;
mod hint_bar;
mod input;
mod overlay;
mod plugin_view;
mod resume;
mod side_chat;
mod side_pane;
mod task_preview;
mod tool_call;
mod transcript;

use std::borrow::Cow;
use std::ops::Range;

use ox_core::agent::SteeringMessage;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use self::completion::{MAX_COMPLETION_ROWS, render_completion_popup};
use self::hint_bar::{HintItem, fit_hint_bar, render_interactive_hint_bar};
use crate::app::{
    App, AppStatus, BackgroundTaskRecord, FullscreenMode, FullscreenNotice, RewindState, TaskState,
    YOLO_MODE_NOTICE_KEY, format_attachment_label, format_elapsed_compact,
};
use crate::input::trigger::ActiveTrigger;
use crate::notices::NoticeSeverity;
use crate::render::hit_map::{HitMap, HitTarget, RewindFooterAction};
use crate::render::statusline::{render_statusline, statusline_height};
use crate::render::wrapping::{
    WrapOptions, clamp_wrapped_lines, ellipsis_for_width, truncate_styled_spans, truncate_to_width,
    wrap_line, wrap_raw_line_ranges,
};
use crate::style::config::{LayoutSlot, TaskStripSegment, TuiConfig};
use crate::style::theme::RenderCtx;

pub(crate) const WIDE_SPLIT_MIN_WIDTH: u16 = 100;

const ASCII_BORDER_SET: symbols::border::Set = symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

pub(super) fn search_icon_prefix(search_icon: &str) -> String {
    if search_icon.is_ascii() {
        format!("{search_icon} ")
    } else {
        format!("{search_icon}  ")
    }
}

/// Places the terminal cursor on a single-line input or search bar at `col_offset` columns from
/// `area.x`, clamped within `area`.
pub(super) fn place_line_cursor(area: Rect, col_offset: usize, frame: &mut Frame) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let max_x = area.x.saturating_add(area.width.saturating_sub(1));
    let cursor_x = area
        .x
        .saturating_add(u16::try_from(col_offset).unwrap_or(u16::MAX))
        .min(max_x);
    frame.set_cursor_position(Position::new(cursor_x, area.y));
}

/// Computes a horizontal window of `value` keeping the byte `cursor` visible within `max_width`
/// display columns, returning `(visible_slice, cursor_col_offset)`.
pub(super) fn slice_horizontal_input_window(
    value: &str,
    cursor: usize,
    max_width: usize,
) -> (String, usize) {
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

/// Sanitizes `value` for single-line rendering and slices a cursor-relative horizontal window
/// fitting within `max_width` display columns.
pub(super) fn slice_sanitized_input_window(
    value: &str,
    cursor: usize,
    max_width: usize,
) -> (String, usize) {
    let clean = crate::sanitize_body_line(value);
    let cursor_byte = value.floor_char_boundary(cursor.min(value.len()));
    let clean_cursor = crate::sanitize_body_line(&value[..cursor_byte])
        .len()
        .min(clean.len());
    slice_horizontal_input_window(&clean, clean_cursor, max_width)
}

pub(super) fn list_item_prefix(is_selected: bool, gutter_width: usize) -> String {
    let width = gutter_width.max(2);
    if is_selected {
        format!(">{}", " ".repeat(width - 1))
    } else {
        " ".repeat(width)
    }
}

pub(super) fn inset_x(area: Rect, pad: u16) -> Rect {
    let pad = pad.min(area.width / 2);
    Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    )
}

pub(super) fn split_fullscreen_content(
    content_area: Rect,
) -> (Rect, Option<Rect>, Rect, Option<Rect>) {
    if content_area.height >= 4 {
        let [header, top, body, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(content_area);
        (header, Some(top), body, Some(bottom))
    } else {
        let [header, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(content_area);
        (header, None, body, None)
    }
}

pub(super) fn render_divider(
    frame: &mut Frame,
    area: Rect,
    style: Style,
    ascii: bool,
    junction: Option<(u16, bool)>,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }

    let rule = if ascii { '-' } else { '─' };
    let split_col = junction.and_then(|(x, top)| {
        (x >= area.x && x < area.x.saturating_add(area.width))
            .then_some((usize::from(x - area.x), top))
    });

    let text: String = if let Some((col, top)) = split_col {
        let ch = if ascii {
            '+'
        } else if top {
            '┬'
        } else {
            '┴'
        };
        let mut s = String::with_capacity(width * rule.len_utf8());
        for _ in 0..col {
            s.push(rule);
        }
        s.push(ch);
        for _ in (col + 1)..width {
            s.push(rule);
        }
        s
    } else {
        std::iter::repeat_n(rule, width).collect()
    };

    frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), area);
}

pub(super) fn fg_only(style: Style) -> Style {
    style
        .fg
        .map_or_else(Style::default, |fg| Style::default().fg(fg))
}

#[derive(Clone, Copy)]
pub(super) struct InlineDraftFooter<'a> {
    pub(super) prefix: &'a str,
    pub(super) draft: &'a str,
    pub(super) cursor: usize,
    pub(super) submit_verb: &'a str,
}

pub(super) fn render_inline_draft_footer(
    footer: InlineDraftFooter<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    let cursor = footer
        .draft
        .floor_char_boundary(footer.cursor.min(footer.draft.len()));
    let before = crate::sanitize_body_line(&footer.draft[..cursor]);
    let after = crate::sanitize_body_line(&footer.draft[cursor..]);
    let draft_text = format!("{before}_{after}");
    let sep = hint_bar::hint_separator(ascii);
    let submit_verb = footer.submit_verb;
    let suffix = format!("  (Enter {submit_verb}{sep}Esc cancel)");
    let prefix_w = footer.prefix.width();
    let full_w = prefix_w + draft_text.width() + suffix.width();
    let (line, cursor_col) = if full_w <= width {
        (
            Line::from(vec![
                Span::styled(footer.prefix.to_owned(), ctx.theme.overlay.title),
                Span::styled(draft_text, ctx.theme.overlay.selected),
                Span::styled(suffix, ctx.theme.chrome.muted),
            ]),
            prefix_w + before.width(),
        )
    } else if prefix_w < width {
        let rem = width - prefix_w;
        let (fitted_draft, rel_cursor) =
            slice_horizontal_input_window(&draft_text, before.len(), rem);
        (
            Line::from(vec![
                Span::styled(footer.prefix.to_owned(), ctx.theme.overlay.title),
                Span::styled(fitted_draft, ctx.theme.overlay.selected),
            ]),
            prefix_w + rel_cursor,
        )
    } else {
        (
            Line::from(Span::styled(
                truncate_to_width(footer.prefix, width, ascii),
                ctx.theme.overlay.title,
            )),
            width.saturating_sub(1),
        )
    };
    frame.render_widget(Paragraph::new(line), area);
    place_line_cursor(area, cursor_col, frame);
}

pub(super) fn bordered_block<'a>(
    borders: Borders,
    rounded: bool,
    border_style: Style,
    ascii: bool,
    padding_x: u16,
) -> Block<'a> {
    let mut block = Block::default().borders(borders).border_style(border_style);
    if padding_x > 0 {
        block = block.padding(Padding::horizontal(padding_x));
    }
    if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else if rounded {
        block.border_type(BorderType::Rounded)
    } else {
        block
    }
}

const HINT_ITEMS: &[HintItem<'static>] = &[
    HintItem::new("Enter send", 0),
    HintItem::new("Shift+Enter newline", 3),
    HintItem::new("Ctrl+O expand", 4),
    HintItem::new("/help", 2),
    HintItem::new("Ctrl+C quit", 1),
];

const MAX_HINT_ROWS: u16 = 2;
const MIN_TRANSCRIPT_ROWS: u16 = 3;
const MAX_PENDING_STEERING_ROWS: usize = 3;
const ACTIVITY_NOTICE_GAP: usize = 2;
const MIN_NOTICE_MESSAGE_COLS: usize = 12;
const MIN_NARROW_NOTICE_MESSAGE_COLS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSlot {
    Configured(LayoutSlot),
    Overlay,
    CompletionPopup,
    BackgroundTaskStrip,
    ContextualHint,
    ActivityNoticeRow,
    ActivityIndicator,
    PendingSteering,
    NoticeBar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityNoticeLayout {
    None,
    NoticeOnly,
    ActivityOnly,
    CoLocated,
    Stacked,
}

struct LayoutPlanInputs<'a> {
    config: &'a TuiConfig,
    overlay_height: Option<u16>,
    completion: Option<&'a ActiveTrigger>,
    task_strip_height: u16,
    has_active_hint: bool,
    hint_height: u16,
    activity_notice: ActivityNoticeLayout,
    pending_steering_rows: u16,
    input_height: u16,
    statusline_height: u16,
}

struct TaskStripPlan {
    range: Range<usize>,
    show_top_overflow: bool,
    show_bottom_row: bool,
}

impl TaskStripPlan {
    fn height(&self) -> u16 {
        let rows = self.range.len()
            + usize::from(self.show_top_overflow)
            + usize::from(self.show_bottom_row);
        u16::try_from(rows).unwrap_or(u16::MAX)
    }
}

pub fn render(app: &App, frame: &mut Frame) {
    let mut hits = app.take_hit_map();
    hits.clear();

    let frame_area = frame.area();
    let ctx = RenderCtx {
        width: frame_area.width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let config = app.tui_config();
    if let Some(mode) = app.fullscreen() {
        render_fullscreen(app, mode, ctx, config, frame, &mut hits);
        app.set_hit_map(hits);
        return;
    }

    if side_pane::render_side_pane_layout(app, ctx, config, frame, frame_area, &mut hits) {
        app.set_hit_map(hits);
        return;
    }

    let show_side_badge = app.side_chat().is_some() || app.is_diff_pane_open();
    render_main_layout(app, config, frame, frame_area, &mut hits, show_side_badge);
    app.set_hit_map(hits);
}

fn render_main_layout(
    app: &App,
    config: &TuiConfig,
    frame: &mut Frame,
    root_area: Rect,
    hits: &mut HitMap,
    show_side_badge: bool,
) {
    let ctx = RenderCtx {
        width: root_area.width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let ascii = config.glyphs.is_ascii();
    let input_height = input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &config.input,
        &config.glyphs.attachment,
        root_area.width,
    );
    let hint_height = compute_hint_height(app, root_area.width);
    let statusline_height = statusline_height(app);
    let completion = if app.overlay().is_none() {
        app.active_trigger()
    } else {
        None
    };

    let overlay_height = app
        .overlay()
        .map(|overlay| overlay::overlay_height(app, overlay, ctx, root_area.height, ascii));
    let pending_steering = app.pending_steering();
    let pending_steering_rows = pending_steering_height(&pending_steering);
    let activity_parts = (app.is_busy() && config.chrome.activity_indicator)
        .then(|| build_activity_parts(app, config))
        .flatten();
    let notice_parts = build_notice_bar_parts(app, ctx, config, ascii);
    let activity_notice = resolve_activity_notice_layout(
        activity_parts.as_ref(),
        notice_parts.as_ref(),
        root_area.width,
    );

    let mut layout_inputs = LayoutPlanInputs {
        config,
        overlay_height,
        completion,
        task_strip_height: 0,
        has_active_hint: app.active_hint().is_some(),
        hint_height,
        activity_notice,
        pending_steering_rows,
        input_height,
        statusline_height,
    };
    let task_strip_plan = plan_task_strip_for_viewport(app, root_area.height, &mut layout_inputs);
    let hint_top_pad = apply_optional_hint_top_pad(app, root_area.height, &mut layout_inputs);
    let (slots, constraints) = build_layout_plan(&layout_inputs);
    let areas = Layout::vertical(constraints).split(root_area);

    for (slot, area) in slots.into_iter().zip(areas.iter().copied()) {
        match slot {
            ResolvedSlot::Configured(LayoutSlot::Header) => {
                render_header(app, ctx, config, show_side_badge, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                transcript::render_transcript(app, ctx, config, frame, area, hits);
            }

            ResolvedSlot::Configured(LayoutSlot::Input) => {
                input::render_input(app, ctx, config, frame, area, hits);
            }

            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline(app, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                render_hints(app, ctx, config, hint_top_pad, frame, area);
            }

            ResolvedSlot::Overlay => {
                render_overlay_slot(app, ctx, config, ascii, frame, area, hits);
            }

            ResolvedSlot::CompletionPopup => {
                if let Some(trigger) = completion {
                    render_completion_popup(trigger, ctx, config, frame, area, hits);
                }
            }

            ResolvedSlot::BackgroundTaskStrip => {
                if let Some(plan) = &task_strip_plan {
                    render_background_task_strip(app, ctx, config, plan, frame, area, hits);
                }
            }

            ResolvedSlot::ActivityNoticeRow => {
                if let (Some(activity), Some(notice)) = (&activity_parts, &notice_parts) {
                    render_activity_and_notice_row(activity, notice, ctx, ascii, frame, area, hits);
                }
            }

            ResolvedSlot::ActivityIndicator => {
                if let Some(activity) = &activity_parts {
                    render_activity_indicator(activity, ctx, ascii, frame, area);
                }
            }

            ResolvedSlot::PendingSteering => {
                render_pending_steering(&pending_steering, ctx, ascii, frame, area);
            }

            ResolvedSlot::NoticeBar => {
                if let Some(notice) = &notice_parts {
                    render_notice_bar(notice, ctx, ascii, frame, area, hits);
                }
            }
        }
    }
}

fn render_overlay_slot(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if let Some(overlay) = app.overlay() {
        overlay::render_overlay(
            app,
            overlay,
            ctx,
            overlay::OverlayChrome {
                search_icon: &config.glyphs.search,
                spinner: config.glyphs.spinner_frame(app.spinner_tick()),
                ascii,
            },
            frame,
            area,
            hits,
        );
    }
}

fn render_fullscreen(
    app: &App,
    mode: &FullscreenMode,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    let [content_area, footer_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
    match mode {
        FullscreenMode::Rewind(state) => {
            transcript::render_rewind_transcript(
                app,
                state,
                ctx,
                config,
                frame,
                content_area,
                hits,
            );
            if let Some(notice) = app.fullscreen_notice() {
                render_fullscreen_notice_footer(notice, ctx, config, frame, footer_area);
            } else {
                render_rewind_footer(state, ctx, config, frame, footer_area, hits);
            }
        }

        FullscreenMode::Resume(state) => {
            resume::render_resume(
                resume::ResumeRenderCtx {
                    app,
                    state,
                    render: ctx,
                    config,
                },
                frame,
                content_area,
                footer_area,
                hits,
            );
        }

        FullscreenMode::PluginView(state) => {
            plugin_view::render_plugin_view(
                plugin_view::PluginViewRenderCtx {
                    state,
                    notice: app.fullscreen_notice(),
                    render: ctx,
                    config,
                },
                frame,
                content_area,
                footer_area,
                hits,
            );
        }

        FullscreenMode::TaskPreview(state) => {
            task_preview::render_task_preview(
                task_preview::TaskPreviewRenderCtx {
                    app,
                    state,
                    render: ctx,
                    config,
                },
                frame,
                content_area,
                footer_area,
                hits,
            );
        }
    }
}

pub(super) fn render_fullscreen_notice_footer(
    notice: &FullscreenNotice,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let (glyph, style) = match notice.severity {
        NoticeSeverity::Error => (config.glyphs.tool_error.as_str(), ctx.theme.tool.error),
        NoticeSeverity::Warn if ascii => ("!", ctx.theme.tool.running),
        NoticeSeverity::Warn => ("⚠", ctx.theme.tool.running),
        NoticeSeverity::Info => (config.glyphs.tool_ok.as_str(), ctx.theme.tool.ok),
    };
    let text = format!("{glyph} {}", notice.message);
    let line = Line::from(Span::styled(truncate_to_width(&text, width, ascii), style));
    frame.render_widget(Paragraph::new(line), area);
}

fn render_rewind_footer(
    state: &RewindState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let selected = state.selected_turn + 1;
    let total = state.turn_count;
    let prefix = format!("Rewind [turn {selected}/{total}]");
    let items = [
        (HintItem::new("↑/↓ turn", 2), None),
        (HintItem::new("Shift+↑/↓ scroll", 4), None),
        (
            HintItem::new("Ctrl+O expand", 5),
            Some(HitTarget::RewindAction(RewindFooterAction::ToggleExpand)),
        ),
        (
            HintItem::new("Enter rewind", 0),
            Some(HitTarget::RewindAction(RewindFooterAction::Rewind)),
        ),
        (
            HintItem::new("f fork", 3),
            Some(HitTarget::RewindAction(RewindFooterAction::Fork)),
        ),
        (
            HintItem::new("Esc cancel", 1),
            Some(HitTarget::RewindAction(RewindFooterAction::Cancel)),
        ),
    ];
    render_interactive_hint_bar(
        Some((&prefix, ctx.theme.overlay.title)),
        &items,
        ctx.theme.chrome.muted,
        config.glyphs.is_ascii(),
        frame,
        area,
        hits,
    );
}

fn resolve_activity_notice_layout(
    activity: Option<&ActivityParts<'_>>,
    notice: Option<&NoticeBarParts<'_>>,
    width: u16,
) -> ActivityNoticeLayout {
    match (activity, notice) {
        (None, None) => ActivityNoticeLayout::None,
        (None, Some(_)) => ActivityNoticeLayout::NoticeOnly,
        (Some(_), None) => ActivityNoticeLayout::ActivityOnly,
        (Some(activity), Some(notice)) => {
            if activity.natural_width() + ACTIVITY_NOTICE_GAP + notice.natural_width()
                <= usize::from(width)
            {
                ActivityNoticeLayout::CoLocated
            } else {
                ActivityNoticeLayout::Stacked
            }
        }
    }
}

fn build_layout_plan(inputs: &LayoutPlanInputs<'_>) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let config = inputs.config;
    let needs_transient_hint =
        inputs.has_active_hint && !config.layout.slots.contains(&LayoutSlot::Hints);
    let transient = [
        (inputs.overlay_height.is_some(), ResolvedSlot::Overlay),
        (inputs.completion.is_some(), ResolvedSlot::CompletionPopup),
        (needs_transient_hint, ResolvedSlot::ContextualHint),
        (
            inputs.activity_notice == ActivityNoticeLayout::CoLocated,
            ResolvedSlot::ActivityNoticeRow,
        ),
        (
            matches!(
                inputs.activity_notice,
                ActivityNoticeLayout::NoticeOnly | ActivityNoticeLayout::Stacked
            ),
            ResolvedSlot::NoticeBar,
        ),
        (
            matches!(
                inputs.activity_notice,
                ActivityNoticeLayout::ActivityOnly | ActivityNoticeLayout::Stacked
            ),
            ResolvedSlot::ActivityIndicator,
        ),
        (
            inputs.pending_steering_rows > 0,
            ResolvedSlot::PendingSteering,
        ),
    ];
    let below_input = [(
        inputs.task_strip_height > 0,
        ResolvedSlot::BackgroundTaskStrip,
    )];
    let extra = transient.iter().filter(|&&(active, _)| active).count()
        + below_input.iter().filter(|&&(active, _)| active).count();
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut transients_inserted = false;
    let mut below_input_inserted = false;

    for &slot in &config.layout.slots {
        if slot == LayoutSlot::Input && !transients_inserted {
            extend_active_slots(&mut slots, &transient);
            transients_inserted = true;
        }
        slots.push(ResolvedSlot::Configured(slot));
        if slot == LayoutSlot::Input && !below_input_inserted {
            extend_active_slots(&mut slots, &below_input);
            below_input_inserted = true;
        }
    }

    if !transients_inserted {
        extend_active_slots(&mut slots, &transient);
    }
    if !below_input_inserted {
        extend_active_slots(&mut slots, &below_input);
    }

    let overlay_h = inputs.overlay_height.unwrap_or(0);
    let completion_h = inputs.completion.map_or(0, |t| {
        u16::try_from(t.candidates.len().min(MAX_COMPLETION_ROWS) + 1).unwrap_or(u16::MAX)
    });
    let constraints = slots
        .iter()
        .map(|slot| match slot {
            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                Constraint::Min(MIN_TRANSCRIPT_ROWS)
            }
            ResolvedSlot::Configured(LayoutSlot::Input) => Constraint::Length(inputs.input_height),
            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                Constraint::Length(inputs.statusline_height)
            }
            ResolvedSlot::Configured(LayoutSlot::Header)
            | ResolvedSlot::ActivityNoticeRow
            | ResolvedSlot::ActivityIndicator
            | ResolvedSlot::NoticeBar => Constraint::Length(1),
            ResolvedSlot::BackgroundTaskStrip => Constraint::Length(inputs.task_strip_height),
            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                Constraint::Length(inputs.hint_height)
            }
            ResolvedSlot::Overlay => Constraint::Length(overlay_h),
            ResolvedSlot::CompletionPopup => Constraint::Length(completion_h),
            ResolvedSlot::PendingSteering => Constraint::Length(inputs.pending_steering_rows),
        })
        .collect();

    (slots, constraints)
}

fn extend_active_slots(slots: &mut Vec<ResolvedSlot>, entries: &[(bool, ResolvedSlot)]) {
    slots.extend(
        entries
            .iter()
            .filter(|&&(active, _)| active)
            .map(|&(_, slot)| slot),
    );
}

pub(super) fn visible_window(len: usize, selected: usize, max_visible: usize) -> Range<usize> {
    let window = len.min(max_visible);
    if window == 0 {
        return 0..0;
    }
    let clamped = selected.min(len.saturating_sub(1));
    let start = if clamped >= window {
        clamped + 1 - window
    } else {
        0
    };
    start..(start + window).min(len)
}

fn render_header(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    show_side_badge: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let sep = &config.glyphs.status_separator;
    let model = crate::sanitize_body_line(app.model_display_name());
    let ox_w = "ox".width();

    let side_badge = show_side_badge
        .then(|| {
            let bullet = if ascii { " * " } else { " • " };
            if let Some(diff) = app.diff_pane() {
                if diff.loading {
                    let spinner = config.glyphs.spinner_frame(app.spinner_tick());
                    Some(format!("{bullet}{spinner} Diff"))
                } else {
                    Some(format!("{bullet}Diff"))
                }
            } else {
                app.side_chat().map(|side| {
                    if side.streaming {
                        let spinner = config.glyphs.spinner_frame(app.spinner_tick());
                        format!("{bullet}{spinner} Side")
                    } else {
                        format!("{bullet}Side")
                    }
                })
            }
        })
        .flatten();
    let mode_badge = app
        .visible_session_mode()
        .and_then(|mode| format_session_mode_badge(mode, ctx, ascii));
    let mode_badge_w = mode_badge.as_ref().map_or(0, |(text, _)| 1 + text.width());
    let side_badge_w = side_badge.as_deref().map_or(0, str::width);

    if ox_w + sep.width() >= width {
        let fitted = truncate_to_width("ox", width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, ctx.theme.overlay.title))),
            area,
        );
        return;
    }

    let mut spans = vec![
        Span::styled("ox", ctx.theme.overlay.title),
        Span::styled(sep.clone(), ctx.theme.chrome.muted),
    ];
    let reserve_mode = mode_badge_w > 0 && ox_w + sep.width() + mode_badge_w <= width;
    let mode_reserved = if reserve_mode { mode_badge_w } else { 0 };
    let reserve_side =
        side_badge_w > 0 && ox_w + sep.width() + mode_reserved + side_badge_w + 4 <= width;
    let side_reserved = if reserve_side { side_badge_w } else { 0 };
    let after_ox = width - ox_w - sep.width() - mode_reserved - side_reserved;
    let cwd = app.cwd().map(crate::sanitize_body_line);
    if let Some(cwd) = cwd.as_deref()
        && (model.width() + sep.width() + cwd.width() <= after_ox
            || model.width() + sep.width() + 4 <= after_ox)
    {
        let cwd_budget = after_ox - model.width() - sep.width();
        spans.push(Span::styled(model.into_owned(), ctx.theme.chrome.muted));
        spans.push(Span::styled(sep.clone(), ctx.theme.chrome.muted));
        spans.push(Span::styled(
            truncate_to_width(cwd, cwd_budget, ascii),
            ctx.theme.chrome.muted,
        ));
    } else if after_ox > 0 {
        spans.push(Span::styled(
            truncate_to_width(&model, after_ox, ascii),
            ctx.theme.chrome.muted,
        ));
    }
    if reserve_side && let Some(badge) = side_badge {
        let badge_style = if app.side_chat().is_some_and(|side| side.streaming) {
            ctx.theme.tool.running
        } else {
            ctx.theme.overlay.title
        };
        spans.push(Span::styled(badge, badge_style));
    }
    if reserve_mode && let Some((text, style)) = mode_badge {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(text, style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(super) fn format_session_mode_badge(
    mode: SessionMode,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Option<(String, Style)> {
    match mode {
        SessionMode::Auto => None,
        SessionMode::Plan => Some(("[PLAN]".to_owned(), ctx.theme.overlay.title)),
        SessionMode::Manual => Some(("[MANUAL]".to_owned(), ctx.theme.tool.running)),
        SessionMode::Yolo => {
            let label = if ascii { " ! YOLO " } else { " ⚠ YOLO " };
            let style = ctx
                .theme
                .tool
                .error
                .add_modifier(Modifier::BOLD | Modifier::REVERSED);
            Some((label.to_owned(), style))
        }
    }
}

fn contextual_hint_has_top_pad(app: &App, config: &TuiConfig) -> bool {
    app.active_hint().is_some()
        && !config.layout.slots.contains(&LayoutSlot::Hints)
        && !app.entries().is_empty()
}

fn compute_hint_height(app: &App, area_width: u16) -> u16 {
    let Some(hint) = app.active_hint() else {
        return 1;
    };
    let rows =
        wrap_raw_line_ranges(&contextual_hint_text(&hint.text), usize::from(area_width)).len();
    u16::try_from(rows)
        .unwrap_or(MAX_HINT_ROWS)
        .clamp(1, MAX_HINT_ROWS)
}

fn render_hints(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    top_pad: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    let ascii = config.glyphs.is_ascii();
    if let Some(hint) = app.active_hint() {
        let mut lines = Vec::new();
        if top_pad {
            lines.push(Line::default());
        }
        lines.extend(wrap_contextual_hint(
            &contextual_hint_text(&hint.text),
            width,
            ctx.theme.chrome.muted,
            ascii,
        ));
        frame.render_widget(Paragraph::new(lines), area);
    } else {
        let line = fit_hint_bar(None, HINT_ITEMS, ctx.theme.chrome.muted, width, ascii);
        frame.render_widget(Paragraph::new(line), area);
    }
}

fn contextual_hint_text(hint_text: &str) -> String {
    format!("Tip: {hint_text}  (Esc to dismiss)")
}

fn wrap_contextual_hint(text: &str, width: usize, style: Style, ascii: bool) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let line = Line::from(Span::styled(text.to_owned(), style));
    let mut wrapped = wrap_line(&line, &WrapOptions::new(width));
    clamp_wrapped_lines(
        &mut wrapped,
        usize::from(MAX_HINT_ROWS),
        width,
        style,
        ascii,
    );
    wrapped
}

fn plan_task_strip_for_viewport(
    app: &App,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> Option<TaskStripPlan> {
    let budget = viewport_height.saturating_sub(reserved_rows_without_task_strip(inputs));
    let plan = plan_task_strip(app, inputs.config, budget);
    inputs.task_strip_height = plan.as_ref().map_or(0, TaskStripPlan::height);
    plan
}

fn apply_optional_hint_top_pad(
    app: &App,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> bool {
    let min_rows =
        reserved_rows_without_task_strip(inputs).saturating_add(inputs.task_strip_height);
    let fits = contextual_hint_has_top_pad(app, inputs.config)
        && min_rows.saturating_add(1) <= viewport_height;
    if fits {
        inputs.hint_height = inputs.hint_height.saturating_add(1);
    }
    fits
}

fn reserved_rows_without_task_strip(inputs: &LayoutPlanInputs<'_>) -> u16 {
    let mut rows = 0u16;
    for &slot in &inputs.config.layout.slots {
        let slot_h = match slot {
            LayoutSlot::Header => 1,
            LayoutSlot::Transcript => MIN_TRANSCRIPT_ROWS,
            LayoutSlot::Input => inputs.input_height,
            LayoutSlot::Statusline => inputs.statusline_height,
            LayoutSlot::Hints => inputs.hint_height,
        };
        rows = rows.saturating_add(slot_h);
    }
    if inputs.has_active_hint && !inputs.config.layout.slots.contains(&LayoutSlot::Hints) {
        rows = rows.saturating_add(inputs.hint_height);
    }
    if let Some(overlay_h) = inputs.overlay_height {
        rows = rows.saturating_add(overlay_h);
    }
    if let Some(trigger) = inputs.completion {
        let completion_h = u16::try_from(trigger.candidates.len().min(MAX_COMPLETION_ROWS) + 1)
            .unwrap_or(u16::MAX);
        rows = rows.saturating_add(completion_h);
    }
    let activity_notice_h = match inputs.activity_notice {
        ActivityNoticeLayout::None => 0,
        ActivityNoticeLayout::NoticeOnly
        | ActivityNoticeLayout::ActivityOnly
        | ActivityNoticeLayout::CoLocated => 1,
        ActivityNoticeLayout::Stacked => 2,
    };
    rows.saturating_add(activity_notice_h)
        .saturating_add(inputs.pending_steering_rows)
}

fn plan_task_strip(app: &App, config: &TuiConfig, max_height: u16) -> Option<TaskStripPlan> {
    let tasks = app.background_tasks();
    let budget = usize::from(max_height);
    if tasks.is_empty() || budget == 0 {
        return None;
    }
    let max_visible = config.tasks.max_visible.max(1).min(tasks.len()).min(budget);
    let focused = app.is_task_strip_focused();
    let anchor = if focused {
        app.selected_task_index().unwrap_or(0)
    } else {
        0
    };
    for visible in (1..=max_visible).rev() {
        let range = visible_window(tasks.len(), anchor, visible);
        let show_top_overflow = range.start > 0;
        let show_bottom_row = focused || range.end < tasks.len();
        let total = range.len() + usize::from(show_top_overflow) + usize::from(show_bottom_row);
        if total <= budget {
            return Some(TaskStripPlan {
                range,
                show_top_overflow,
                show_bottom_row,
            });
        }
    }

    let range = visible_window(tasks.len(), anchor, 1);
    let show_bottom_row = budget >= 2 && (focused || range.end < tasks.len());
    let show_top_overflow = budget >= 2 && !show_bottom_row && range.start > 0;
    Some(TaskStripPlan {
        range,
        show_top_overflow,
        show_bottom_row,
    })
}

fn render_background_task_strip(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    plan: &TaskStripPlan,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let tasks = app.background_tasks();
    if width == 0 || height == 0 || tasks.is_empty() {
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let running_glyph = config.glyphs.tool_running_frame(app.spinner_tick());
    let focused = app.is_task_strip_focused();
    let selected_idx = focused.then(|| app.selected_task_index()).flatten();
    let now = app.task_clock_now();
    let has_summary_segment = config.tasks.segments.contains(&TaskStripSegment::Summary);

    let mut lines = Vec::with_capacity(usize::from(plan.height()));
    let mut row_y = 0usize;

    if plan.show_top_overflow {
        let arrow = if ascii { "^" } else { "↑" };
        let label = format!("  {arrow} {} more", plan.range.start);
        lines.push(Line::from(Span::styled(
            truncate_to_width(&label, width, ascii),
            ctx.theme.chrome.muted,
        )));
        row_y += 1;
    }

    for idx in plan.range.clone() {
        let task = &tasks[idx];
        let selected = selected_idx == Some(idx);
        let prefix = if selected {
            if ascii { "> " } else { "› " }
        } else {
            "  "
        };
        let elapsed_text = format_elapsed_compact(task.elapsed(now));
        let core_w = measure_task_row_core_width(task, config, running_glyph, &elapsed_text);
        let summary = has_summary_segment.then(|| task.live_summary()).flatten();
        let summary_budget = width.saturating_sub(prefix.width() + core_w);
        let row_spans = build_task_row_spans(TaskRowView {
            task,
            ctx,
            config,
            prefix,
            running_glyph,
            elapsed_text: &elapsed_text,
            summary: summary.as_deref(),
            summary_budget,
            selected,
            ascii,
        });
        let total_width: usize = row_spans.iter().map(Span::width).sum();
        let rendered_spans = if total_width > width {
            let ellipsis = ellipsis_for_width(width, ascii);
            let visible_limit = width.saturating_sub(ellipsis.width());
            let ellipsis_style = if selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.chrome.muted
            };
            truncate_styled_spans(row_spans, visible_limit, ellipsis, ellipsis_style)
        } else {
            row_spans
        };
        lines.push(Line::from(rendered_spans));
        if row_y < height {
            hits.push_row_span(area, row_y, 0, width, HitTarget::TaskChip(idx));
        }
        row_y += 1;
    }

    if plan.show_bottom_row {
        let hidden_below = tasks.len().saturating_sub(plan.range.end);
        lines.push(build_task_strip_footer_line(
            focused,
            hidden_below,
            ctx,
            width,
            ascii,
        ));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn build_task_strip_footer_line(
    focused: bool,
    hidden_below: usize,
    ctx: RenderCtx<'_>,
    width: usize,
    ascii: bool,
) -> Line<'static> {
    let muted = ctx.theme.chrome.muted;
    let down_arrow = if ascii { "v" } else { "↓" };

    if !focused {
        let prefix = format!("  {down_arrow} {hidden_below} more");
        let focus_hint = if ascii {
            "Down to focus"
        } else {
            "↓ to focus"
        };
        let items = [HintItem::new(focus_hint, 0)];
        return fit_hint_bar(Some((&prefix, muted)), &items, muted, width, ascii);
    }

    let select_hint = if ascii {
        "Up/Down select"
    } else {
        "↑/↓ select"
    };
    let items = [
        HintItem::new(select_hint, 2),
        HintItem::new("Enter open", 0),
        HintItem::new("k cancel", 3),
        HintItem::new("x dismiss", 4),
        HintItem::new("Esc back", 1),
    ];
    if hidden_below > 0 {
        let prefix = format!("  {down_arrow} {hidden_below} more");
        fit_hint_bar(Some((&prefix, muted)), &items, muted, width, ascii)
    } else if width <= 2 {
        Line::default()
    } else {
        let inner = fit_hint_bar(None, &items, muted, width - 2, ascii);
        let mut spans = Vec::with_capacity(inner.spans.len() + 1);
        spans.push(Span::styled("  ", muted));
        spans.extend(inner.spans);
        Line::from(spans)
    }
}

fn measure_task_row_core_width(
    task: &BackgroundTaskRecord,
    config: &TuiConfig,
    running_glyph: &str,
    elapsed_text: &str,
) -> usize {
    let icon_w = match &task.state {
        TaskState::Running(_) => running_glyph.width() + 1,
        TaskState::Waiting => 0,
        TaskState::Completed => config.glyphs.tool_ok.width() + 1,
        TaskState::Cancelled | TaskState::Failed(_) => config.glyphs.tool_error.width() + 1,
    };
    let mut width = icon_w + crate::sanitize_body_line(&task.name).width();
    for &segment in &config.tasks.segments {
        match segment {
            TaskStripSegment::Model => {
                if let Some(model) = task.model() {
                    width += 3 + crate::sanitize_body_line(model).width();
                }
            }
            TaskStripSegment::Elapsed => {
                width += 1 + elapsed_text.width();
            }
            TaskStripSegment::Summary => {}
        }
    }
    match &task.state {
        TaskState::Waiting => width += " (waiting)".width(),
        TaskState::Cancelled => width += " (cancelled)".width(),
        TaskState::Running(_) | TaskState::Completed | TaskState::Failed(_) => {}
    }
    width
}

#[derive(Clone, Copy)]
struct TaskRowView<'a> {
    task: &'a BackgroundTaskRecord,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    prefix: &'a str,
    running_glyph: &'a str,
    elapsed_text: &'a str,
    summary: Option<&'a str>,
    summary_budget: usize,
    selected: bool,
    ascii: bool,
}

fn build_task_row_spans(view: TaskRowView<'_>) -> Vec<Span<'static>> {
    let TaskRowView {
        task,
        ctx,
        config,
        prefix,
        running_glyph,
        elapsed_text,
        summary,
        summary_budget,
        selected,
        ascii,
    } = view;
    let ok_glyph = &config.glyphs.tool_ok;
    let error_glyph = &config.glyphs.tool_error;
    let mut spans = vec![Span::styled(prefix.to_owned(), ctx.theme.chrome.muted)];

    let name = crate::sanitize_body_line(&task.name).into_owned();
    match &task.state {
        TaskState::Running(_) => {
            spans.push(Span::styled(
                format!("{running_glyph} "),
                ctx.theme.tool.running,
            ));
            spans.push(Span::styled(name, ctx.theme.overlay.title));
        }
        TaskState::Waiting => {
            spans.push(Span::styled(name, ctx.theme.chrome.muted));
        }
        TaskState::Completed => {
            spans.push(Span::styled(format!("{ok_glyph} "), ctx.theme.tool.ok));
            spans.push(Span::styled(name, ctx.theme.chrome.muted));
        }
        TaskState::Cancelled => {
            spans.push(Span::styled(
                format!("{error_glyph} "),
                ctx.theme.chrome.muted,
            ));
            spans.push(Span::styled(name, ctx.theme.chrome.muted));
        }
        TaskState::Failed(_) => {
            spans.push(Span::styled(
                format!("{error_glyph} "),
                ctx.theme.tool.error,
            ));
            spans.push(Span::styled(name, ctx.theme.tool.error));
        }
    }

    for &segment in &config.tasks.segments {
        match segment {
            TaskStripSegment::Model => {
                if let Some(model) = task.model() {
                    let model = crate::sanitize_body_line(model);
                    spans.push(Span::styled(format!(" ({model})"), ctx.theme.chrome.muted));
                }
            }
            TaskStripSegment::Elapsed => {
                spans.push(Span::styled(
                    format!(" {elapsed_text}"),
                    ctx.theme.chrome.muted,
                ));
            }
            TaskStripSegment::Summary => {
                if let Some(detail) = summary
                    && summary_budget >= 4
                {
                    let fitted = truncate_to_width(detail, summary_budget - 2, ascii);
                    spans.push(Span::styled(format!(": {fitted}"), ctx.theme.chrome.muted));
                }
            }
        }
    }

    match &task.state {
        TaskState::Waiting => {
            spans.push(Span::styled(" (waiting)", ctx.theme.chrome.muted));
        }
        TaskState::Cancelled => {
            spans.push(Span::styled(" (cancelled)", ctx.theme.chrome.muted));
        }
        TaskState::Running(_) | TaskState::Completed | TaskState::Failed(_) => {}
    }

    if selected {
        for span in &mut spans {
            span.style = ctx.theme.overlay.selected;
        }
    }
    spans
}

struct ActivityParts<'a> {
    spinner: &'a str,
    spinner_prefix: String,
    label: String,
    elapsed: Option<String>,
}

impl ActivityParts<'_> {
    fn natural_width(&self) -> usize {
        self.spinner_prefix.width()
            + self.label.width()
            + self.elapsed.as_deref().map_or(0, str::width)
    }
}

fn build_activity_parts<'a>(app: &App, config: &'a TuiConfig) -> Option<ActivityParts<'a>> {
    let label = match app.status() {
        AppStatus::Idle => return None,
        AppStatus::Thinking | AppStatus::Streaming => "Thinking...".to_owned(),
        AppStatus::RunningTool(name) => {
            let name = crate::sanitize_body_line(name);
            format!("Running {name}...")
        }
        AppStatus::Compacting {
            attempt,
            max_attempts,
            ..
        } => {
            if *attempt <= 1 {
                "Compacting context...".to_owned()
            } else {
                format!("Compacting context (attempt {attempt}/{max_attempts})...")
            }
        }
    };
    let spinner = config.glyphs.spinner_frame(app.spinner_tick());
    Some(ActivityParts {
        spinner,
        spinner_prefix: format!("{spinner} "),
        label,
        elapsed: app.elapsed_turn_secs().map(|secs| format!(" ({secs}s)")),
    })
}

fn render_activity_indicator(
    parts: &ActivityParts<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }
    let prefix_w = parts.spinner_prefix.width();
    if prefix_w >= width {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(parts.spinner, width, ascii),
                ctx.theme.tool.running,
            ))),
            area,
        );
        return;
    }

    let remaining = width - prefix_w;
    let mut spans = vec![Span::styled(
        parts.spinner_prefix.clone(),
        ctx.theme.tool.running,
    )];
    if let Some(secs_text) = &parts.elapsed
        && (parts.label.width() + secs_text.width() <= remaining
            || secs_text.width() + 4 <= remaining)
    {
        let label_budget = remaining - secs_text.width();
        spans.push(Span::styled(
            truncate_to_width(&parts.label, label_budget, ascii),
            ctx.theme.overlay.title,
        ));
        spans.push(Span::styled(secs_text.clone(), ctx.theme.chrome.muted));
    } else {
        spans.push(Span::styled(
            truncate_to_width(&parts.label, remaining, ascii),
            ctx.theme.overlay.title,
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_activity_and_notice_row(
    activity: &ActivityParts<'_>,
    notice: &NoticeBarParts<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let activity_w = u16::try_from(activity.natural_width())
        .unwrap_or(area.width)
        .min(area.width);
    let activity_area = Rect::new(area.x, area.y, activity_w, area.height);
    render_activity_indicator(activity, ctx, ascii, frame, activity_area);

    let gap = u16::try_from(ACTIVITY_NOTICE_GAP).unwrap_or(0);
    let notice_offset = activity_w.saturating_add(gap).min(area.width);
    let notice_area = Rect::new(
        area.x.saturating_add(notice_offset),
        area.y,
        area.width.saturating_sub(notice_offset),
        area.height,
    );
    render_notice_bar(notice, ctx, ascii, frame, notice_area, hits);
}

fn pending_steering_height(queued: &[SteeringMessage]) -> u16 {
    u16::try_from(queued.len().min(MAX_PENDING_STEERING_ROWS)).unwrap_or(u16::MAX)
}

fn render_pending_steering(
    queued: &[SteeringMessage],
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if queued.is_empty() || width == 0 {
        return;
    }

    let style = ctx.theme.chrome.muted;
    let visible_items = if queued.len() > MAX_PENDING_STEERING_ROWS {
        MAX_PENDING_STEERING_ROWS - 1
    } else {
        queued.len()
    };

    let mut lines = Vec::with_capacity(queued.len().min(MAX_PENDING_STEERING_ROWS));
    for item in &queued[..visible_items] {
        let row = format_pending_steering_row(item, ascii);
        let fitted = truncate_to_width(&row, width, ascii);
        lines.push(Line::from(Span::styled(fitted, style)));
    }

    if queued.len() > MAX_PENDING_STEERING_ROWS {
        let extra = queued.len() - visible_items;
        let overflow = if ascii {
            format!("  ... +{extra} more queued")
        } else {
            format!("  … +{extra} more queued")
        };
        let fitted = truncate_to_width(&overflow, width, ascii);
        lines.push(Line::from(Span::styled(fitted, style)));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn format_pending_steering_row(msg: &SteeringMessage, ascii: bool) -> String {
    let prefix = if ascii { "> Queued: " } else { "↳ Queued: " };
    let clean_text = crate::sanitize_body_line(&msg.text);
    let collapsed: String = clean_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let attachment_tag = match msg.attachments.as_slice() {
        [] => None,
        [
            ContentBlock::Attachment {
                media_type,
                filename,
                ..
            },
        ] => Some(format_attachment_label(media_type, filename.as_deref())),
        [_] => Some("[1 attachment]".to_owned()),
        many => Some(format!("[{} attachments]", many.len())),
    };

    match (collapsed.is_empty(), attachment_tag) {
        (false, Some(tag)) => format!("{prefix}{collapsed} {tag}"),
        (false, None) => format!("{prefix}{collapsed}"),
        (true, Some(tag)) => format!("{prefix}{tag}"),
        (true, None) => prefix.trim_end().to_owned(),
    }
}

struct NoticeBarParts<'a> {
    prefix: String,
    message: Cow<'a, str>,
    hint_text: Option<String>,
    extra_text: Option<String>,
    indicator_style: Style,
    message_style: Style,
}

impl NoticeBarParts<'_> {
    fn natural_width(&self) -> usize {
        self.prefix.width()
            + self.message.width()
            + self.hint_text.as_deref().map_or(0, str::width)
            + self.extra_text.as_deref().map_or(0, str::width)
            + 1
    }
}

fn build_notice_bar_parts<'a>(
    app: &'a App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    ascii: bool,
) -> Option<NoticeBarParts<'a>> {
    let primary = app.notices().primary()?;
    let (indicator, indicator_style, message_style) =
        notice_indicator_and_styles(primary, ctx, config, app.spinner_tick(), ascii);
    let sep = &config.glyphs.status_separator;
    let hint_text = primary
        .action_hint
        .as_deref()
        .map(|hint| format!("{sep}{}", crate::sanitize_body_line(hint)));
    let extra = app.notices().len().saturating_sub(1);
    let extra_text = (extra > 0).then(|| format!(" (+{extra})"));
    Some(NoticeBarParts {
        prefix: format!("{indicator} "),
        message: crate::sanitize_body_line(&primary.message),
        hint_text,
        extra_text,
        indicator_style,
        message_style,
    })
}

fn build_notice_spans(
    parts: &NoticeBarParts<'_>,
    message: String,
    include_hint: bool,
    include_extra: bool,
    muted_style: Style,
) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::styled(parts.prefix.clone(), parts.indicator_style),
        Span::styled(message, parts.message_style),
    ];
    if include_hint && let Some(hint) = &parts.hint_text {
        spans.push(Span::styled(hint.clone(), muted_style));
    }
    if include_extra && let Some(badge) = &parts.extra_text {
        spans.push(Span::styled(badge.clone(), muted_style));
    }
    spans
}

fn render_notice_bar(
    parts: &NoticeBarParts<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let area_width = usize::from(area.width);
    if area_width == 0 || area.height == 0 {
        return;
    }

    // Reserve 1 trailing column when space allows so wide glyphs in `prefix` never clip the last
    // character off the right edge.
    let right_margin = usize::from(area_width > 1);
    let width = area_width - right_margin;
    let prefix_w = parts.prefix.width();
    let msg_w = parts.message.width();
    let hint_w = parts.hint_text.as_deref().map_or(0, str::width);
    let extra_w = parts.extra_text.as_deref().map_or(0, str::width);
    let muted = ctx.theme.chrome.muted;

    let spans = if prefix_w + msg_w + hint_w + extra_w <= width {
        build_notice_spans(parts, parts.message.as_ref().to_owned(), true, true, muted)
    } else if hint_w > 0 && prefix_w + MIN_NOTICE_MESSAGE_COLS + hint_w + extra_w <= width {
        let msg_budget = width - prefix_w - hint_w - extra_w;
        build_notice_spans(
            parts,
            truncate_to_width(&parts.message, msg_budget, ascii),
            true,
            true,
            muted,
        )
    } else if prefix_w + msg_w + extra_w <= width {
        build_notice_spans(parts, parts.message.as_ref().to_owned(), false, true, muted)
    } else if extra_w > 0 && prefix_w + MIN_NARROW_NOTICE_MESSAGE_COLS + extra_w <= width {
        let msg_budget = width - prefix_w - extra_w;
        build_notice_spans(
            parts,
            truncate_to_width(&parts.message, msg_budget, ascii),
            false,
            true,
            muted,
        )
    } else if prefix_w < width {
        let msg_budget = width - prefix_w;
        build_notice_spans(
            parts,
            truncate_to_width(&parts.message, msg_budget, ascii),
            false,
            false,
            muted,
        )
    } else {
        vec![Span::styled(
            truncate_to_width(&format!("{}{}", parts.prefix, parts.message), width, ascii),
            parts.indicator_style,
        )]
    };

    let content_w: usize = spans.iter().map(Span::width).sum();
    let max_pill_w = area.width.saturating_sub(u16::from(area.width > 1));
    let pill_w = u16::try_from(content_w)
        .unwrap_or(max_pill_w)
        .min(max_pill_w);
    let pill_x = area.x.saturating_add(max_pill_w.saturating_sub(pill_w));
    let pill_area = Rect::new(pill_x, area.y, pill_w, 1);
    hits.push(pill_area, HitTarget::NoticeBar);
    frame.render_widget(Paragraph::new(Line::from(spans)), pill_area);
}

fn notice_indicator_and_styles<'a>(
    notice: &crate::notices::Notice,
    ctx: RenderCtx<'_>,
    config: &'a TuiConfig,
    spinner_tick: usize,
    ascii: bool,
) -> (&'a str, Style, Style) {
    let message_style = match notice.severity {
        NoticeSeverity::Error if notice.key == YOLO_MODE_NOTICE_KEY => ctx
            .theme
            .tool
            .error
            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        NoticeSeverity::Error => ctx.theme.tool.error,
        NoticeSeverity::Warn => ctx.theme.tool.running,
        NoticeSeverity::Info if notice.spinner => ctx.theme.overlay.title,
        NoticeSeverity::Info => ctx.theme.chrome.muted,
    };
    if notice.spinner {
        let indicator_style = if notice.severity == NoticeSeverity::Error {
            ctx.theme.tool.error
        } else {
            ctx.theme.tool.running
        };
        return (
            config.glyphs.spinner_frame(spinner_tick),
            indicator_style,
            message_style,
        );
    }
    let glyph = match notice.severity {
        NoticeSeverity::Error => config.glyphs.tool_error.as_str(),
        NoticeSeverity::Warn if ascii => "!",
        NoticeSeverity::Warn => "⚠",
        NoticeSeverity::Info if ascii => "*",
        NoticeSeverity::Info => "·",
    };
    (glyph, message_style, message_style)
}

#[cfg(test)]
mod tests;
