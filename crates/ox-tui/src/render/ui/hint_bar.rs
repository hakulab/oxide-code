//! Priority-fitting single-line hint and footer bar layout.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;

/// A single hint bar entry with display text and selection priority (lower = higher priority).
#[derive(Debug, Clone, Copy)]
pub(super) struct HintItem<'a> {
    pub(super) text: &'a str,
    pub(super) priority: u8,
}

impl<'a> HintItem<'a> {
    pub(super) const fn new(text: &'a str, priority: u8) -> Self {
        Self { text, priority }
    }
}

/// Separator placed between adjacent items in hint bars and metadata rows.
pub(super) const fn hint_separator(ascii: bool) -> &'static str {
    if ascii { " | " } else { " · " }
}

/// Fits an optional leading prefix span and as many prioritized hint items as cleanly fit within
/// `max_width` display columns.
///
/// The prefix is always shown (truncated with `…` or `...` if it alone exceeds `max_width`).
/// Remaining items are selected in ascending `priority` order (ties broken by slice order) and
/// emitted in their original slice order, separated by [`hint_separator`].
pub(super) fn fit_hint_bar(
    prefix: Option<(&str, Style)>,
    items: &[HintItem<'_>],
    hint_style: Style,
    max_width: usize,
    ascii: bool,
) -> Line<'static> {
    fit_hint_bar_with_rects(prefix, items, hint_style, max_width, ascii).0
}

/// Fits a hint bar into `inner`, records hit regions for items paired with `Some` targets, and
/// renders the resulting [`Line`] into `frame`.
pub(super) fn render_interactive_hint_bar(
    prefix: Option<(&str, Style)>,
    items: &[(HintItem<'_>, Option<HitTarget>)],
    hint_style: Style,
    ascii: bool,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    let hint_items: Vec<HintItem<'_>> = items.iter().map(|&(item, _)| item).collect();
    let (line, item_rects) = fit_hint_bar_with_rects(
        prefix,
        &hint_items,
        hint_style,
        usize::from(inner.width),
        ascii,
    );
    for (item_idx, x_off, width) in item_rects {
        if let Some(target) = items.get(item_idx).and_then(|&(_, target)| target) {
            let rect =
                Rect::new(inner.x.saturating_add(x_off), inner.y, width, 1).intersection(inner);
            hits.push(rect, target);
        }
    }
    frame.render_widget(Paragraph::new(line), inner);
}

/// Fits a hint bar like [`fit_hint_bar`] and returns `(item_index, x_offset, width)` display
/// column spans for each included item.
fn fit_hint_bar_with_rects(
    prefix: Option<(&str, Style)>,
    items: &[HintItem<'_>],
    hint_style: Style,
    max_width: usize,
    ascii: bool,
) -> (Line<'static>, Vec<(usize, u16, u16)>) {
    if max_width == 0 {
        return (Line::default(), Vec::new());
    }

    let separator = hint_separator(ascii);
    let mut spans = Vec::new();
    let mut used = 0usize;
    let has_prefix = if let Some((prefix_text, prefix_style)) = prefix {
        let fitted = truncate_to_width(prefix_text, max_width, ascii);
        used = fitted.width();
        spans.push(Span::styled(fitted, prefix_style));
        true
    } else {
        false
    };

    let sep_width = separator.width();
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&idx| (items[idx].priority, idx));

    let mut included = vec![false; items.len()];
    let mut included_count = 0usize;

    for idx in order {
        let item_width = items[idx].text.width();
        let needs_sep = has_prefix || included_count > 0;
        let extra = item_width + if needs_sep { sep_width } else { 0 };
        if used + extra <= max_width {
            included[idx] = true;
            used += extra;
            included_count += 1;
        }
    }

    let mut item_rects = Vec::with_capacity(included_count);
    if included_count > 0 {
        let mut col = if has_prefix {
            spans.push(Span::styled(separator, hint_style));
            spans[0].width() + sep_width
        } else {
            0
        };
        let mut joined = String::new();
        let mut emitted = 0usize;
        for (idx, item) in items.iter().enumerate() {
            if !included[idx] {
                continue;
            }
            if emitted > 0 {
                joined.push_str(separator);
                col += sep_width;
            }
            let item_w = item.text.width();
            item_rects.push((
                idx,
                u16::try_from(col).unwrap_or(u16::MAX),
                u16::try_from(item_w).unwrap_or(u16::MAX),
            ));
            joined.push_str(item.text);
            col += item_w;
            emitted += 1;
        }
        spans.push(Span::styled(joined, hint_style));
    }

    (Line::from(spans), item_rects)
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;
    use unicode_width::UnicodeWidthStr as _;

    use super::{HintItem, fit_hint_bar};
    use crate::test_support::line_text;

    #[test]
    fn fit_hint_bar_drops_lower_priority_items_and_preserves_display_order() {
        let items = [
            HintItem::new("↑/↓ turn", 2),
            HintItem::new("Shift+↑/↓ scroll", 4),
            HintItem::new("Ctrl+O expand", 5),
            HintItem::new("Enter rewind", 0),
            HintItem::new("f fork", 3),
            HintItem::new("Esc cancel", 1),
        ];
        let prefix = Some(("Rewind [turn 2/3]", Style::default()));

        let cases = [
            (
                100,
                "Rewind [turn 2/3] · ↑/↓ turn · Shift+↑/↓ scroll · Ctrl+O expand · Enter rewind · f fork · Esc cancel",
            ),
            (
                60,
                "Rewind [turn 2/3] · ↑/↓ turn · Enter rewind · Esc cancel",
            ),
            (50, "Rewind [turn 2/3] · Enter rewind · Esc cancel"),
            (40, "Rewind [turn 2/3] · Enter rewind"),
            (20, "Rewind [turn 2/3]"),
            (12, "Rewind [tur…"),
            (0, ""),
        ];

        for (width, expected) in cases {
            let line = fit_hint_bar(prefix, &items, Style::default(), width, false);
            let actual = line_text(&line);
            assert_eq!(actual, expected, "width={width}");
            assert!(actual.width() <= width, "width={width}, actual={actual:?}");
        }
    }

    #[test]
    fn fit_hint_bar_without_prefix_handles_narrow_widths_and_ascii_mode() {
        let items = [
            HintItem::new("Enter send", 0),
            HintItem::new("Shift+Enter newline", 3),
            HintItem::new("Ctrl+O expand", 4),
            HintItem::new("/help", 2),
            HintItem::new("Ctrl+C quit", 1),
        ];

        let cases = [
            (
                80,
                "Enter send | Shift+Enter newline | Ctrl+O expand | /help | Ctrl+C quit",
            ),
            (40, "Enter send | /help | Ctrl+C quit"),
            (20, "Enter send | /help"),
            (12, "Enter send"),
            (5, "/help"),
            (4, ""),
        ];

        for (width, expected) in cases {
            let line = fit_hint_bar(None, &items, Style::default(), width, true);
            let actual = line_text(&line);
            assert_eq!(actual, expected, "width={width}");
            assert!(actual.width() <= width, "width={width}, actual={actual:?}");
        }
    }
}
