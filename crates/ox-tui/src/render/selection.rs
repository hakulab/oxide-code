//! Screen-buffer text selection normalization, highlight rendering, and extraction.

use std::ops::RangeInclusive;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr as _;

/// Reading-order screen selection clamped to a single [`Rect`] region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectionRange {
    pub(crate) start: Position,
    pub(crate) end: Position,
    pub(crate) region: Rect,
}

impl SelectionRange {
    #[must_use]
    pub(crate) fn new(anchor: Position, focus: Position, region: Rect) -> Option<Self> {
        if region.width == 0 || region.height == 0 {
            return None;
        }
        let a = clamp_to_rect(anchor, region);
        let b = clamp_to_rect(focus, region);
        let (start, end) = if (a.y, a.x) <= (b.y, b.x) {
            (a, b)
        } else {
            (b, a)
        };
        Some(Self { start, end, region })
    }
}

#[must_use]
pub(crate) fn clamp_to_rect(pos: Position, region: Rect) -> Position {
    if region.width == 0 || region.height == 0 {
        return pos;
    }
    let max_x = region.right().saturating_sub(1);
    let max_y = region.bottom().saturating_sub(1);
    Position::new(pos.x.clamp(region.x, max_x), pos.y.clamp(region.y, max_y))
}

pub(crate) fn apply_selection_highlight(buf: &mut Buffer, range: SelectionRange) {
    let Some((bounds, rows)) = clipped_rows(buf, range) else {
        return;
    };
    for y in rows {
        let Some((x0, x1)) = row_span_in_buffer(buf, bounds, range, y, true) else {
            continue;
        };
        for x in x0..=x1 {
            buf[(x, y)].modifier.insert(Modifier::REVERSED);
        }
    }
}

#[must_use]
pub(crate) fn extract_selected_text(buf: &Buffer, range: SelectionRange) -> String {
    let Some((bounds, rows)) = clipped_rows(buf, range) else {
        return String::new();
    };
    let mut lines = Vec::with_capacity(usize::from(rows.end() - rows.start()) + 1);
    for y in rows {
        let Some((x0, x1)) = row_span_in_buffer(buf, bounds, range, y, false) else {
            lines.push(String::new());
            continue;
        };
        let mut line = String::new();
        let mut x = x0;
        while x <= x1 {
            let sym = buf[(x, y)].symbol();
            line.push_str(sym);
            let step = u16::try_from(sym.width().max(1)).unwrap_or(1);
            match x.checked_add(step) {
                Some(next) => x = next,
                None => break,
            }
        }
        lines.push(line.trim_end_matches(' ').to_owned());
    }
    lines.join("\n")
}

fn clipped_rows(buf: &Buffer, range: SelectionRange) -> Option<(Rect, RangeInclusive<u16>)> {
    let bounds = range.region.intersection(buf.area);
    if bounds.width == 0 || bounds.height == 0 {
        return None;
    }
    let start_y = range.start.y.max(bounds.y);
    let end_y = range.end.y.min(bounds.bottom().saturating_sub(1));
    (start_y <= end_y).then_some((bounds, start_y..=end_y))
}

fn row_span_in_buffer(
    buf: &Buffer,
    bounds: Rect,
    range: SelectionRange,
    y: u16,
    extend_trailing_wide: bool,
) -> Option<(u16, u16)> {
    let max_x = bounds.right().saturating_sub(1);
    let mut x0 = if y == range.start.y {
        range.start.x
    } else {
        bounds.x
    }
    .clamp(bounds.x, max_x);
    let mut x1 = if y == range.end.y { range.end.x } else { max_x }.clamp(bounds.x, max_x);
    if x0 > x1 {
        return None;
    }

    // Snap leading edge back if it lands on the continuation cell of a wide glyph.
    if x0 > bounds.x && buf[(x0 - 1, y)].symbol().width() > 1 {
        x0 -= 1;
    }
    if extend_trailing_wide {
        let end_w = buf[(x1, y)].symbol().width();
        if end_w > 1 {
            let extra = u16::try_from(end_w - 1).unwrap_or(1);
            x1 = x1.saturating_add(extra).min(max_x);
        }
    }
    Some((x0, x1))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ratatui::buffer::Buffer;
    use ratatui::layout::{Position, Rect};
    use ratatui::style::{Modifier, Style};

    use super::{SelectionRange, apply_selection_highlight, extract_selected_text};

    #[test]
    fn selection_range_normalizes_reading_order_and_clamps_to_region() {
        let region = Rect::new(2, 1, 10, 4);

        assert_eq!(
            SelectionRange::new(Position::new(0, 0), Position::new(5, 2), Rect::ZERO),
            None
        );

        let reversed = SelectionRange::new(Position::new(15, 9), Position::new(0, 0), region)
            .expect("non-empty region");
        assert_eq!(reversed.start, Position::new(2, 1));
        assert_eq!(reversed.end, Position::new(11, 4));
        assert_eq!(reversed.region, region);

        let same_row = SelectionRange::new(Position::new(8, 2), Position::new(4, 2), region)
            .expect("non-empty region");
        assert_eq!(same_row.start, Position::new(4, 2));
        assert_eq!(same_row.end, Position::new(8, 2));
    }

    #[test]
    fn extract_selected_text_handles_ascii_multiline_and_region_clipping() {
        let buf = buffer_from_lines(
            &[
                "│ one two    │ side1",
                "│ three four │ side2",
                "│ five six   │ side3",
            ],
            20,
        );
        let left_pane = Rect::new(2, 0, 10, 3);
        let range = SelectionRange::new(Position::new(6, 0), Position::new(5, 2), left_pane)
            .expect("valid range");

        let extracted = extract_selected_text(&buf, range);

        assert_eq!(extracted, "two\nthree four\nfive");
    }

    #[test]
    fn extract_and_highlight_snap_wide_cjk_and_emoji_boundaries() {
        let mut buf = buffer_from_lines(&["ab你好cd🚀ef"], 16);
        let region = buf.area;
        // 'a'=0, 'b'=1, '你'=2..3, '好'=4..5, 'c'=6, 'd'=7, '🚀'=8..9, 'e'=10, 'f'=11
        // Start on trailing half of '你' (col 3), end on leading half of '🚀' (col 8).
        let range =
            SelectionRange::new(Position::new(3, 0), Position::new(8, 0), region).expect("range");

        let extracted = extract_selected_text(&buf, range);
        assert_eq!(extracted, "你好cd🚀");

        apply_selection_highlight(&mut buf, range);
        assert!(!buf[(1, 0)].modifier.contains(Modifier::REVERSED));
        for col in 2..=9 {
            assert!(
                buf[(col, 0)].modifier.contains(Modifier::REVERSED),
                "col {col} should be reversed"
            );
        }
        assert!(!buf[(10, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn extract_and_highlight_clip_disjoint_and_partially_overlapping_regions() {
        let mut buf = buffer_from_lines(&["row01a", "row02b"], 6);

        let disjoint = SelectionRange::new(
            Position::new(10, 5),
            Position::new(14, 6),
            Rect::new(10, 5, 5, 2),
        )
        .expect("non-empty disjoint region");
        assert_eq!(extract_selected_text(&buf, disjoint), "");
        apply_selection_highlight(&mut buf, disjoint);
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                assert!(!buf[(x, y)].modifier.contains(Modifier::REVERSED));
            }
        }

        let partial_region = Rect::new(3, 0, 8, 4);
        let partial = SelectionRange::new(Position::new(4, 0), Position::new(9, 3), partial_region)
            .expect("non-empty partial region");
        assert_eq!(
            extract_selected_text(&buf, partial),
            indoc! {"
                1a
                02b"
            }
        );
        apply_selection_highlight(&mut buf, partial);
        assert!(!buf[(3, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(4, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(5, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(2, 1)].modifier.contains(Modifier::REVERSED));
        for x in 3..=5 {
            assert!(buf[(x, 1)].modifier.contains(Modifier::REVERSED));
        }
    }

    fn buffer_from_lines(lines: &[&str], width: u16) -> Buffer {
        let height = u16::try_from(lines.len()).expect("lines fit in u16");
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        for (row, line) in lines.iter().enumerate() {
            let y = u16::try_from(row).expect("row fits in u16");
            buf.set_string(0, y, line, Style::default());
        }
        buf
    }
}
