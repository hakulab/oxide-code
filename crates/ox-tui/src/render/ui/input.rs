//! Multi-line input box layout, rendering, and cursor placement.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::{bordered_block, format_session_mode_badge};
use crate::app::{App, FocusTarget, NormalFocus, PendingAttachment};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{wrap_lines, wrap_raw_line_ranges};
use crate::style::config::{InputBorderStyle, TuiConfig, TuiInputConfig};
use crate::style::theme::RenderCtx;

pub(super) struct CursorLayout<'a> {
    pub(super) input: &'a str,
    pub(super) raw_cursor: usize,
    pub(super) prompt: &'a str,
    pub(super) continuation_pad: &'a str,
    pub(super) prompt_width: u16,
    pub(super) chip_rows: usize,
    pub(super) content_area: Rect,
}

pub(super) fn count_prompted_visual_lines(
    input: &str,
    prompt: &str,
    content_width: usize,
) -> usize {
    let prompt_pad = " ".repeat(prompt.width());
    input
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx == 0 {
                prompt
            } else {
                prompt_pad.as_str()
            };
            let prefixed = format!("{prefix}{line}");
            wrap_raw_line_ranges(&prefixed, content_width).len()
        })
        .sum()
}

pub(super) fn build_prompted_input_lines(
    input: &str,
    prompt: &str,
    continuation_pad: &str,
    placeholder: &str,
    prompt_style: Style,
    body_style: Style,
    placeholder_style: Style,
) -> Vec<Line<'static>> {
    if input.is_empty() {
        return vec![Line::from(vec![
            Span::styled(prompt.to_owned(), prompt_style),
            Span::styled(placeholder.to_owned(), placeholder_style),
        ])];
    }
    input
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx == 0 {
                Span::styled(prompt.to_owned(), prompt_style)
            } else {
                Span::raw(continuation_pad.to_owned())
            };
            Line::from(vec![prefix, Span::styled(line.to_owned(), body_style)])
        })
        .collect()
}

pub(super) fn compute_input_height(
    input: &str,
    pending_attachments: &[PendingAttachment],
    cfg: &TuiInputConfig,
    attachment_glyph: &str,
    area_width: u16,
) -> u16 {
    let min_rows = cfg.min_height.max(1);
    let max_rows = cfg.max_height.max(min_rows);
    let content_width = input_content_width(cfg, area_width);
    let visual_lines = count_prompted_visual_lines(input, &cfg.prompt, content_width);
    let content_lines = u16::try_from(visual_lines)
        .unwrap_or(max_rows)
        .clamp(min_rows, max_rows);
    let chip_rows = u16::try_from(attachment_chip_rows(
        pending_attachments,
        attachment_glyph,
        content_width,
    ))
    .unwrap_or(0);
    let border_rows = match cfg.border {
        InputBorderStyle::TopBottom | InputBorderStyle::Rounded => 2,
        InputBorderStyle::None => 0,
    };
    content_lines
        .saturating_add(chip_rows)
        .saturating_add(border_rows)
}

fn input_content_width(cfg: &TuiInputConfig, area_width: u16) -> usize {
    let border_chrome = match cfg.border {
        InputBorderStyle::Rounded => 4,
        InputBorderStyle::TopBottom | InputBorderStyle::None => 0,
    };
    usize::from(area_width.saturating_sub(border_chrome))
}

fn attachment_chip_rows(
    attachments: &[PendingAttachment],
    glyph: &str,
    content_width: usize,
) -> usize {
    if attachments.is_empty() {
        return 0;
    }
    let (text, _) = attachment_chip_text_with_ranges(attachments, glyph);
    wrap_raw_line_ranges(&text, content_width).len()
}

pub(super) fn render_input(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cfg = &config.input;
    let ascii = config.glyphs.is_ascii();
    let focused =
        !app.is_busy() && app.focus_target() == FocusTarget::Normal(NormalFocus::Composer);
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };

    let mode_badge = format_session_mode_badge(app.session_mode(), ctx, ascii);
    let content_area =
        render_input_border(cfg.border, border_style, mode_badge, ascii, frame, area);
    let prompt_style = if focused {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };
    let prompt_width = u16::try_from(cfg.prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));

    let (lines, chip_rows) = build_input_lines(
        app,
        ctx,
        config,
        prompt_style,
        &continuation_pad,
        content_area,
        hits,
    );
    frame.render_widget(Paragraph::new(lines), content_area);

    if focused && content_area.width > 0 && content_area.height > 0 {
        let layout = CursorLayout {
            input: app.input(),
            raw_cursor: app.cursor(),
            prompt: &cfg.prompt,
            continuation_pad: &continuation_pad,
            prompt_width,
            chip_rows,
            content_area,
        };
        place_input_cursor(&layout, frame);
    }
}

fn render_input_border(
    border: InputBorderStyle,
    border_style: Style,
    mode_badge: Option<(String, Style)>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) -> Rect {
    let mut block = match border {
        InputBorderStyle::TopBottom => bordered_block(
            Borders::TOP | Borders::BOTTOM,
            false,
            border_style,
            ascii,
            0,
        ),
        InputBorderStyle::Rounded => bordered_block(Borders::ALL, true, border_style, ascii, 1),
        InputBorderStyle::None => return area,
    };
    if let Some((label, style)) = mode_badge {
        block = block.title_top(Line::from(Span::styled(label, style)).right_aligned());
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn build_input_lines(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    prompt_style: Style,
    continuation_pad: &str,
    content_area: Rect,
    hits: &mut HitMap,
) -> (Vec<Line<'static>>, usize) {
    let cfg = &config.input;
    let content_width = usize::from(content_area.width);
    let mut lines = Vec::new();
    let chip_rows = if app.pending_attachments().is_empty() {
        0
    } else {
        let (full_text, chip_ranges) =
            attachment_chip_text_with_ranges(app.pending_attachments(), &config.glyphs.attachment);
        let wrapped_ranges = wrap_raw_line_ranges(&full_text, content_width);
        record_attachment_chip_hits(
            &full_text,
            &chip_ranges,
            &wrapped_ranges,
            content_area,
            hits,
        );
        lines.extend(wrapped_ranges.iter().map(|&(start, end)| {
            Line::from(Span::styled(
                full_text[start..end].to_owned(),
                ctx.theme.message.user_prefix,
            ))
        }));
        wrapped_ranges.len()
    };

    let placeholder = if app.is_busy() {
        "Working..."
    } else {
        cfg.placeholder.as_str()
    };
    let raw_input_lines = build_prompted_input_lines(
        app.input(),
        &cfg.prompt,
        continuation_pad,
        placeholder,
        prompt_style,
        ctx.theme.message.user_body,
        ctx.theme.chrome.muted,
    );

    lines.extend(wrap_lines(&raw_input_lines, content_width));
    (lines, chip_rows)
}

fn record_attachment_chip_hits(
    full_text: &str,
    chip_ranges: &[(usize, usize)],
    wrapped_ranges: &[(usize, usize)],
    content_area: Rect,
    hits: &mut HitMap,
) {
    if content_area.width == 0 || content_area.height == 0 {
        return;
    }
    for (row_idx, &(row_start, row_end)) in wrapped_ranges.iter().enumerate() {
        if row_idx >= usize::from(content_area.height) {
            break;
        }
        for (chip_idx, &(chip_start, chip_end)) in chip_ranges.iter().enumerate() {
            let ov_start = chip_start.max(row_start);
            let ov_end = chip_end.min(row_end);
            if ov_start < ov_end {
                let x_off = full_text[row_start..ov_start].width();
                let width = full_text[ov_start..ov_end].width();
                hits.push_row_span(
                    content_area,
                    row_idx,
                    x_off,
                    width,
                    HitTarget::AttachmentChip(chip_idx),
                );
            }
        }
    }
}

pub(super) fn place_input_cursor(layout: &CursorLayout<'_>, frame: &mut Frame) {
    let content_width = usize::from(layout.content_area.width);
    let cursor = layout.raw_cursor.min(layout.input.len());
    let mut cursor_row = layout.chip_rows;
    let mut cursor_col = usize::from(layout.prompt_width);
    let mut line_byte_start = 0usize;

    for (idx, full_line) in layout.input.split('\n').enumerate() {
        let line_prefix = if idx == 0 {
            layout.prompt
        } else {
            layout.continuation_pad
        };
        let prefixed = format!("{line_prefix}{full_line}");
        let ranges = wrap_raw_line_ranges(&prefixed, content_width);
        let line_byte_end = line_byte_start + full_line.len();
        if cursor <= line_byte_end {
            let target = line_prefix.len() + (cursor - line_byte_start);
            if let Some((row_offset, &(start, _))) = ranges
                .iter()
                .enumerate()
                .find(|&(_, &(_, end))| target <= end)
            {
                cursor_row += row_offset;
                cursor_col = prefixed[start..target.max(start)].width();
            } else if let Some(&(start, _)) = ranges.last() {
                cursor_row += ranges.len().saturating_sub(1);
                cursor_col = prefixed[start..target.max(start)].width();
            }
            break;
        }
        cursor_row += ranges.len();
        line_byte_start = line_byte_end + 1;
    }
    let max_x = layout
        .content_area
        .x
        .saturating_add(layout.content_area.width.saturating_sub(1));
    let max_y = layout
        .content_area
        .y
        .saturating_add(layout.content_area.height.saturating_sub(1));
    let cursor_x = layout
        .content_area
        .x
        .saturating_add(u16::try_from(cursor_col).unwrap_or(u16::MAX))
        .min(max_x);
    let cursor_y = layout
        .content_area
        .y
        .saturating_add(u16::try_from(cursor_row).unwrap_or(u16::MAX))
        .min(max_y);
    frame.set_cursor_position(Position::new(cursor_x, cursor_y));
}

fn attachment_chip_text_with_ranges(
    attachments: &[PendingAttachment],
    glyph: &str,
) -> (String, Vec<(usize, usize)>) {
    let mut text = String::new();
    let mut ranges = Vec::with_capacity(attachments.len());
    for (idx, att) in attachments.iter().enumerate() {
        if idx > 0 {
            text.push(' ');
        }
        let start = text.len();
        if glyph.is_empty() {
            text.push_str(&att.label);
        } else {
            text.push_str(glyph);
            text.push(' ');
            text.push_str(&att.label);
        }
        ranges.push((start, text.len()));
    }
    (text, ranges)
}
