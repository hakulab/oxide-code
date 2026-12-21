use std::ops::Range;

use ox_core::permissions::SessionMode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::hint_bar;
use crate::app::FullscreenNotice;
use crate::notices::NoticeSeverity;
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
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
    style: Style,
    ascii: bool,
    junction: Option<(u16, bool)>,
    frame: &mut Frame,
    area: Rect,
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

#[cfg(test)]
mod tests {
    use super::slice_horizontal_input_window;

    #[test]
    fn slice_horizontal_input_window_handles_wide_chars_at_narrow_width() {
        let (visible, cursor_col) = slice_horizontal_input_window("中", "中".len(), 2);
        assert_eq!(visible, "");
        assert_eq!(cursor_col, 0);

        let (visible, cursor_col) = slice_horizontal_input_window("中a", "中a".len(), 2);
        assert_eq!(visible, "a");
        assert_eq!(cursor_col, 1);

        let (visible, cursor_col) = slice_horizontal_input_window("中文", "中文".len(), 4);
        assert_eq!(visible, "文");
        assert_eq!(cursor_col, 2);
    }
}
