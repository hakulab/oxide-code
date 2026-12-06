//! Multi-line input box layout, rendering, and cursor placement.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::{ASCII_BORDER_SET, inset_horizontal};
use crate::app::{App, PendingAttachment};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{wrap_lines, wrap_raw_line_ranges};
use crate::style::config::{InputBorderStyle, TuiInputConfig};
use crate::style::theme::RenderCtx;

fn input_content_width(cfg: &TuiInputConfig, area_width: u16) -> usize {
    let inner_width = area_width.saturating_sub(2);
    let pad = cfg.padding_x.min(inner_width / 2);
    usize::from(inner_width.saturating_sub(pad.saturating_mul(2)))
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

fn attachment_chip_text(attachments: &[PendingAttachment], glyph: &str) -> String {
    attachment_chip_text_with_ranges(attachments, glyph).0
}

fn record_attachment_chip_hits(
    attachments: &[PendingAttachment],
    glyph: &str,
    content_area: Rect,
    hits: &mut HitMap,
) {
    if attachments.is_empty() || content_area.width == 0 || content_area.height == 0 {
        return;
    }
    let (full_text, chip_ranges) = attachment_chip_text_with_ranges(attachments, glyph);
    let wrapped_ranges = wrap_raw_line_ranges(&full_text, usize::from(content_area.width));
    for (row_idx, &(row_start, row_end)) in wrapped_ranges.iter().enumerate() {
        if row_idx >= usize::from(content_area.height) {
            break;
        }
        let y = content_area
            .y
            .saturating_add(u16::try_from(row_idx).unwrap_or(u16::MAX));
        for (chip_idx, &(chip_start, chip_end)) in chip_ranges.iter().enumerate() {
            let ov_start = chip_start.max(row_start);
            let ov_end = chip_end.min(row_end);
            if ov_start < ov_end {
                let x_off = full_text[row_start..ov_start].width();
                let width = full_text[ov_start..ov_end].width();
                let rect = Rect::new(
                    content_area
                        .x
                        .saturating_add(u16::try_from(x_off).unwrap_or(u16::MAX)),
                    y,
                    u16::try_from(width).unwrap_or(u16::MAX),
                    1,
                )
                .intersection(content_area);
                hits.push(rect, HitTarget::AttachmentChip(chip_idx));
            }
        }
    }
}

fn attachment_chip_rows(
    attachments: &[PendingAttachment],
    glyph: &str,
    content_width: usize,
) -> usize {
    if attachments.is_empty() {
        return 0;
    }
    let text = attachment_chip_text(attachments, glyph);
    wrap_raw_line_ranges(&text, content_width).len()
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
    let prompt_pad = " ".repeat(cfg.prompt.width());
    let visual_lines: usize = input
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let line_prefix = if idx == 0 {
                cfg.prompt.as_str()
            } else {
                prompt_pad.as_str()
            };
            let prefixed = format!("{line_prefix}{line}");
            wrap_raw_line_ranges(&prefixed, content_width).len()
        })
        .sum();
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
        InputBorderStyle::TopBottom | InputBorderStyle::Rounded | InputBorderStyle::Plain => 2,
        InputBorderStyle::None => 0,
    };
    content_lines
        .saturating_add(chip_rows)
        .saturating_add(border_rows)
}

fn render_input_border(
    border: InputBorderStyle,
    border_style: Style,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) -> Rect {
    let block = match border {
        InputBorderStyle::TopBottom => Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .padding(Padding::horizontal(1))
            .border_style(border_style),
        InputBorderStyle::Rounded => Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style),
        InputBorderStyle::Plain => Block::bordered().border_style(border_style),
        InputBorderStyle::None => {
            return Block::default().padding(Padding::horizontal(1)).inner(area);
        }
    };
    let block = if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else {
        block
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

struct CursorLayout<'a> {
    input: &'a str,
    raw_cursor: usize,
    prompt: &'a str,
    continuation_pad: &'a str,
    prompt_width: u16,
    chip_rows: usize,
    content_area: Rect,
}

fn build_input_lines(
    app: &App,
    ctx: RenderCtx<'_>,
    cfg: &TuiInputConfig,
    attachment_glyph: &str,
    prompt_style: Style,
    continuation_pad: &str,
    content_width: usize,
) -> (Vec<Line<'static>>, usize) {
    let mut raw_lines = Vec::new();
    let chip_rows = if app.pending_attachments().is_empty() {
        0
    } else {
        let chip_line = Line::from(Span::styled(
            attachment_chip_text(app.pending_attachments(), attachment_glyph),
            ctx.theme.message.user_prefix,
        ));
        let rows = wrap_lines(std::slice::from_ref(&chip_line), content_width).len();
        raw_lines.push(chip_line);
        rows
    };

    if app.input().is_empty() {
        let placeholder = if app.is_busy() {
            "Working..."
        } else {
            cfg.placeholder.as_str()
        };
        raw_lines.push(Line::from(vec![
            Span::styled(cfg.prompt.clone(), prompt_style),
            Span::styled(placeholder.to_owned(), ctx.theme.chrome.muted),
        ]));
    } else {
        raw_lines.extend(app.input().split('\n').enumerate().map(|(idx, line)| {
            let prefix = if idx == 0 {
                Span::styled(cfg.prompt.clone(), prompt_style)
            } else {
                Span::raw(continuation_pad.to_owned())
            };
            Line::from(vec![
                prefix,
                Span::styled(line.to_owned(), ctx.theme.message.user_body),
            ])
        }));
    }

    (wrap_lines(&raw_lines, content_width), chip_rows)
}

#[expect(
    clippy::too_many_arguments,
    reason = "input renderer takes app state, config, frame, area, and hit map"
)]
pub(super) fn render_input(
    app: &App,
    ctx: RenderCtx<'_>,
    cfg: &TuiInputConfig,
    attachment_glyph: &str,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let focused = app.overlay().is_none() && !app.is_busy();
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };

    let inner = render_input_border(cfg.border, border_style, ascii, frame, area);

    let content_area = inset_horizontal(inner, cfg.padding_x);
    let prompt_style = if focused {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };
    let prompt_width = u16::try_from(cfg.prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));

    let content_width = usize::from(content_area.width);
    let (lines, chip_rows) = build_input_lines(
        app,
        ctx,
        cfg,
        attachment_glyph,
        prompt_style,
        &continuation_pad,
        content_width,
    );
    record_attachment_chip_hits(
        app.pending_attachments(),
        attachment_glyph,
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

fn place_input_cursor(layout: &CursorLayout<'_>, frame: &mut Frame) {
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
