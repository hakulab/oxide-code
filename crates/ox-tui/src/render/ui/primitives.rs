//! Shared layout, border, cursor, scrolling, and footer primitives for TUI views.

use std::ops::Range;

use ox_core::permissions::SessionMode;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar;
use crate::app::{FullscreenNotice, TopScrollState};
use crate::notices::NoticeSeverity;
use crate::render::wrapping::truncate_to_width;
use crate::style::config::{TuiConfig, TuiGlyphsConfig};
use crate::style::theme::RenderCtx;

pub(crate) const WIDE_SPLIT_MIN_WIDTH: u16 = 100;
pub(super) const CHROME_LEFT_RAIL: u16 = 2;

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

/// Computes a horizontal window of `value` keeping the byte `cursor` visible within `max_width`
/// display columns, returning `(visible_slice, cursor_col_offset)`.
fn slice_horizontal_input_window(value: &str, cursor: usize, max_width: usize) -> (String, usize) {
    if max_width == 0 {
        return (String::new(), 0);
    }
    let cursor_byte = value.floor_char_boundary(cursor.min(value.len()));
    let cursor_col = value[..cursor_byte].width();
    let scroll_x = cursor_col.saturating_sub(max_width.saturating_sub(1));

    let mut col = 0usize;
    let mut start_col = None;
    let mut visible = String::new();
    for grapheme in Span::raw(value).styled_graphemes(Style::default()) {
        let sym = grapheme.symbol;
        let sym_width = sym.width();
        if start_col.is_none() {
            if col < scroll_x {
                col += sym_width;
                continue;
            }
            start_col = Some(col);
        }
        let prev_len = visible.len();
        visible.push_str(sym);
        if visible.width() > max_width {
            visible.truncate(prev_len);
            break;
        }
        col += sym_width;
    }

    let rel_cursor = start_col.map_or(0, |origin| cursor_col.saturating_sub(origin));
    (visible, rel_cursor)
}

pub(super) fn disclosure_chevron(glyphs: &TuiGlyphsConfig, expanded: bool) -> String {
    let glyph = if expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    format!("{glyph} ")
}

pub(super) fn list_item_prefix(is_selected: bool, gutter_width: usize, ascii: bool) -> String {
    let width = gutter_width.max(2);
    if is_selected {
        let marker = if ascii { '>' } else { '›' };
        let padding = " ".repeat(width - 1);
        format!("{marker}{padding}")
    } else {
        " ".repeat(width)
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScrollSummary {
    pub(super) first_row: usize,
    pub(super) last_row: usize,
    pub(super) total_rows: usize,
}

impl ScrollSummary {
    pub(super) fn format_range(self) -> String {
        let Self {
            first_row,
            last_row,
            total_rows,
        } = self;
        format!("{first_row}-{last_row}/{total_rows}")
    }
}

pub(super) fn render_scrolled_lines(
    lines: &[Line<'static>],
    scroll: &TopScrollState,
    frame: &mut Frame,
    area: Rect,
) -> Option<ScrollSummary> {
    if area.width == 0 || area.height == 0 {
        _ = scroll.record_viewport(0, 0);
        return None;
    }

    let total_rows = lines.len();
    let viewport_rows = usize::from(area.height);
    let max_scroll = u16::try_from(total_rows.saturating_sub(viewport_rows)).unwrap_or(u16::MAX);
    let effective_scroll = usize::from(scroll.record_viewport(area.height, max_scroll));
    let end = effective_scroll
        .saturating_add(viewport_rows)
        .min(total_rows);
    let visible: Vec<Line<'static>> = lines[effective_scroll..end].to_vec();
    frame.render_widget(Paragraph::new(visible), area);

    (total_rows > viewport_rows).then_some(ScrollSummary {
        first_row: effective_scroll + 1,
        last_row: end,
        total_rows,
    })
}

pub(super) fn render_split_header(
    left_text: &str,
    left_style: Style,
    right_text: Option<&str>,
    right_style: Style,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }

    let (left_area, right_area) = match right_text {
        Some(label) if !label.is_empty() && label.width() + 2 < width => {
            let right_w = u16::try_from(label.width()).unwrap_or(area.width);
            let [left, _, right] = Layout::horizontal([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(right_w),
            ])
            .areas(area);
            (left, Some((right, label)))
        }
        _ => (area, None),
    };

    let fitted = truncate_to_width(left_text, usize::from(left_area.width), ascii);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(fitted, left_style))),
        left_area,
    );

    if let Some((right, label)) = right_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(label, right_style)))
                .alignment(Alignment::Right),
            right,
        );
    }
}

pub(super) fn render_footer_with_scroll(
    scroll_summary: Option<ScrollSummary>,
    muted_style: Style,
    frame: &mut Frame,
    area: Rect,
    render_left: impl FnOnce(&mut Frame, Rect),
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let scroll_text = scroll_summary.map(ScrollSummary::format_range);
    let scroll_w = scroll_text.as_deref().map_or(0, str::width);

    let (left_area, scroll_area) = if let Some(ref text) = scroll_text
        && usize::from(area.width) > scroll_w + 12
    {
        let sw = u16::try_from(scroll_w).unwrap_or(0);
        let [left, _, right] = Layout::horizontal([
            Constraint::Min(1),
            Constraint::Length(2),
            Constraint::Length(sw),
        ])
        .areas(area);
        (left, Some((right, text.as_str())))
    } else {
        (area, None)
    };

    render_left(frame, left_area);

    if let Some((right_rect, text)) = scroll_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, muted_style))).alignment(Alignment::Right),
            right_rect,
        );
    }
}

pub(super) fn inset_left(area: Rect, cols: u16) -> Rect {
    if area.width > cols.saturating_add(4) {
        Rect::new(
            area.x.saturating_add(cols),
            area.y,
            area.width.saturating_sub(cols),
            area.height,
        )
    } else {
        area
    }
}

pub(crate) fn inset_x(area: Rect, pad: u16) -> Rect {
    let pad = pad.min(area.width / 2);
    Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    )
}

pub(crate) fn split_fullscreen_frame(area: Rect) -> [Rect; 2] {
    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area)
}

pub(crate) fn split_fullscreen_content(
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
) -> (&'static str, Style) {
    let (label, base_style) = match mode {
        SessionMode::Auto => (" AUTO ", ctx.theme.chrome.muted),
        SessionMode::Plan => (" PLAN ", ctx.theme.overlay.title),
        SessionMode::Manual => (" MANUAL ", ctx.theme.tool.running),
        SessionMode::Yolo => (
            if ascii { " ! YOLO " } else { " ⚠ YOLO " },
            ctx.theme.tool.error,
        ),
    };
    (
        label,
        base_style.add_modifier(Modifier::BOLD | Modifier::REVERSED),
    )
}

pub(super) fn render_fullscreen_notice_footer(
    notice: &FullscreenNotice,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    render_notice_footer_message(notice.severity, &notice.message, ctx, config, frame, area);
}

pub(super) fn render_notice_footer_message(
    severity: NoticeSeverity,
    message: &str,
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
    let accent_style = ctx.theme.chrome_accent_style();
    let (glyph, style) = match severity {
        NoticeSeverity::Error => (config.glyphs.tool_error.as_str(), ctx.theme.tool.error),
        NoticeSeverity::Danger if ascii => ("!", ctx.theme.tool.error.add_modifier(Modifier::BOLD)),
        NoticeSeverity::Danger => ("⚠", ctx.theme.tool.error.add_modifier(Modifier::BOLD)),
        NoticeSeverity::Warn if ascii => ("!", ctx.theme.tool.running),
        NoticeSeverity::Warn => ("⚠", ctx.theme.tool.running),
        NoticeSeverity::Accent if ascii => ("*", accent_style),
        NoticeSeverity::Accent => ("◆", accent_style),
        NoticeSeverity::Info => (config.glyphs.tool_ok.as_str(), ctx.theme.tool.ok),
    };
    let text = format!("{glyph} {message}");
    let line = Line::from(Span::styled(truncate_to_width(&text, width, ascii), style));
    frame.render_widget(Paragraph::new(line), area);
}

pub(super) fn highlight_selected_row(
    mut line: Line<'static>,
    width: usize,
    selected_style: Style,
) -> Line<'static> {
    let mut used_width = 0usize;
    for span in &mut line.spans {
        span.style = selected_style;
        used_width += span.width();
    }
    if let Some(pad) = width.checked_sub(used_width)
        && pad > 0
    {
        line.spans
            .push(Span::styled(" ".repeat(pad), selected_style));
    }
    line
}

pub(super) fn format_relative_age(now_ms: i64, updated_at_ms: i64) -> String {
    let diff_secs = now_ms.saturating_sub(updated_at_ms) / 1_000;
    if diff_secs < 60 {
        "now".to_owned()
    } else if diff_secs < 3_600 {
        let mins = diff_secs / 60;
        format!("{mins}m")
    } else if diff_secs < 86_400 {
        let hours = diff_secs / 3_600;
        format!("{hours}h")
    } else {
        let days = diff_secs / 86_400;
        format!("{days}d")
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};

    use super::{format_relative_age, highlight_selected_row, slice_horizontal_input_window};

    #[test]
    fn highlight_selected_row_restyles_all_spans_and_pads_to_width() {
        let selected = Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let line = Line::from(vec![
            Span::styled("› ", Style::default().fg(Color::DarkGray)),
            Span::styled("Title", Style::default().fg(Color::White)),
            Span::styled(" [current]", Style::default().fg(Color::Yellow)),
        ]);

        let highlighted = highlight_selected_row(line, 22, selected);

        assert_eq!(highlighted.width(), 22);
        assert!(
            highlighted.spans.iter().all(|span| span.style == selected),
            "every span including trailing pad must use selected style"
        );
        assert_eq!(
            highlighted.spans.last().map(|span| span.content.as_ref()),
            Some("     ")
        );

        let exact = highlight_selected_row(Line::from(Span::raw("12345")), 5, selected);
        assert_eq!(exact.spans.len(), 1);
        assert_eq!(exact.spans[0].style, selected);

        let overflow = highlight_selected_row(Line::from(Span::raw("1234567")), 5, selected);
        assert_eq!(overflow.spans.len(), 1);
        assert_eq!(overflow.spans[0].style, selected);
        assert_eq!(overflow.width(), 7);
    }

    #[test]
    fn format_relative_age_uses_compact_units() {
        let now = 10_000_000_000_i64;
        assert_eq!(format_relative_age(now, now - 59_000), "now");
        assert_eq!(format_relative_age(now, now - 60_000), "1m");
        assert_eq!(format_relative_age(now, now - 3_599_000), "59m");
        assert_eq!(format_relative_age(now, now - 3_600_000), "1h");
        assert_eq!(format_relative_age(now, now - 86_400_000), "1d");
        assert_eq!(format_relative_age(now, now - 3 * 86_400_000), "3d");
    }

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
