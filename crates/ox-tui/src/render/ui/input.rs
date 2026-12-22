//! Multi-line input box layout, rendering, and cursor placement.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::primitives::{bordered_block, format_session_mode_badge};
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
            let sanitized = crate::sanitize_body_line(line);
            let prefixed = format!("{prefix}{sanitized}");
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
            Line::from(vec![
                prefix,
                Span::styled(crate::sanitize_body_line(line).into_owned(), body_style),
            ])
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
    let composer_focused = app.focus_target() == FocusTarget::Normal(NormalFocus::Composer);
    let active_chrome = !app.is_busy() && composer_focused;
    let border_style = if active_chrome {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };

    let mode_badge = app
        .visible_session_mode()
        .and_then(|mode| format_session_mode_badge(mode, ctx, ascii));
    let content_area =
        render_input_border(cfg.border, border_style, mode_badge, ascii, frame, area);
    let prompt_style = if active_chrome {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };

    let (lines, scroll_y, cursor_pos) =
        build_input_lines_and_scroll(app, ctx, config, prompt_style, content_area, hits);
    let visible_lines: Vec<Line<'static>> = lines
        .into_iter()
        .skip(scroll_y)
        .take(usize::from(content_area.height))
        .collect();
    frame.render_widget(Paragraph::new(visible_lines), content_area);

    if composer_focused && content_area.width > 0 && content_area.height > 0 {
        place_input_cursor(content_area, cursor_pos.0, cursor_pos.1, scroll_y, frame);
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

fn build_input_lines_and_scroll(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    prompt_style: Style,
    content_area: Rect,
    hits: &mut HitMap,
) -> (Vec<Line<'static>>, usize, (usize, usize)) {
    let cfg = &config.input;
    let prompt_width = u16::try_from(cfg.prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));
    let content_width = usize::from(content_area.width);
    let mut lines = Vec::new();

    let chip_data = if app.pending_attachments().is_empty() {
        None
    } else {
        let (full_text, chip_ranges) =
            attachment_chip_text_with_ranges(app.pending_attachments(), &config.glyphs.attachment);
        let wrapped_ranges = wrap_raw_line_ranges(&full_text, content_width);
        Some((full_text, chip_ranges, wrapped_ranges))
    };
    let chip_rows = chip_data.as_ref().map_or(0, |(_, _, ranges)| ranges.len());

    let layout = CursorLayout {
        input: app.input(),
        raw_cursor: app.cursor(),
        prompt: &cfg.prompt,
        continuation_pad: &continuation_pad,
        prompt_width,
        chip_rows,
        content_area,
    };
    let (cursor_row, cursor_col) = compute_input_cursor(&layout);
    let scroll_y = if content_area.width > 0 && content_area.height > 0 {
        compute_vertical_scroll(cursor_row, content_area.height)
    } else {
        0
    };

    if let Some((full_text, chip_ranges, wrapped_ranges)) = chip_data {
        record_attachment_chip_hits(
            &full_text,
            &chip_ranges,
            &wrapped_ranges,
            scroll_y,
            content_area,
            hits,
        );
        lines.extend(wrapped_ranges.iter().map(|&(start, end)| {
            Line::from(Span::styled(
                full_text[start..end].to_owned(),
                ctx.theme.message.user_prefix,
            ))
        }));
    }

    let placeholder = if app.is_busy() {
        "Working..."
    } else {
        cfg.placeholder.as_str()
    };
    let raw_input_lines = build_prompted_input_lines(
        app.input(),
        &cfg.prompt,
        &continuation_pad,
        placeholder,
        prompt_style,
        ctx.theme.message.user_body,
        ctx.theme.chrome.muted,
    );

    lines.extend(wrap_lines(&raw_input_lines, content_width));
    (lines, scroll_y, (cursor_row, cursor_col))
}

fn record_attachment_chip_hits(
    full_text: &str,
    chip_ranges: &[(usize, usize)],
    wrapped_ranges: &[(usize, usize)],
    scroll_y: usize,
    content_area: Rect,
    hits: &mut HitMap,
) {
    if content_area.width == 0 || content_area.height == 0 {
        return;
    }
    for (row_idx, &(row_start, row_end)) in wrapped_ranges.iter().enumerate() {
        let Some(visible_row) = row_idx.checked_sub(scroll_y) else {
            continue;
        };
        if visible_row >= usize::from(content_area.height) {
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
                    visible_row,
                    x_off,
                    width,
                    HitTarget::AttachmentChip(chip_idx),
                );
            }
        }
    }
}

pub(super) fn compute_input_cursor(layout: &CursorLayout<'_>) -> (usize, usize) {
    let content_width = usize::from(layout.content_area.width);
    if content_width == 0 {
        return (layout.chip_rows, 0);
    }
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
        let sanitized = crate::sanitize_body_line(full_line);
        let prefixed = format!("{line_prefix}{sanitized}");
        let ranges = wrap_raw_line_ranges(&prefixed, content_width);
        let line_byte_end = line_byte_start + full_line.len();
        if cursor <= line_byte_end {
            let raw_offset = full_line.floor_char_boundary(cursor - line_byte_start);
            let sanitized_prefix_len = crate::sanitize_body_line(&full_line[..raw_offset])
                .len()
                .min(sanitized.len());
            let target = prefixed.floor_char_boundary(line_prefix.len() + sanitized_prefix_len);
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
    (cursor_row, cursor_col)
}

pub(super) const fn compute_vertical_scroll(cursor_row: usize, viewport_height: u16) -> usize {
    cursor_row.saturating_sub(viewport_height.saturating_sub(1) as usize)
}

pub(super) fn place_input_cursor(
    content_area: Rect,
    cursor_row: usize,
    cursor_col: usize,
    scroll_y: usize,
    frame: &mut Frame,
) {
    let max_x = content_area
        .x
        .saturating_add(content_area.width.saturating_sub(1));
    let max_y = content_area
        .y
        .saturating_add(content_area.height.saturating_sub(1));
    let cursor_x = content_area
        .x
        .saturating_add(u16::try_from(cursor_col).unwrap_or(u16::MAX))
        .min(max_x);
    let visible_row = cursor_row.saturating_sub(scroll_y);
    let cursor_y = content_area
        .y
        .saturating_add(u16::try_from(visible_row).unwrap_or(u16::MAX))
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
        let label = crate::sanitize_body_line(&att.label);
        if glyph.is_empty() {
            text.push_str(&label);
        } else {
            text.push_str(glyph);
            text.push(' ');
            text.push_str(&label);
        }
        ranges.push((start, text.len()));
    }
    (text, ranges)
}
