//! Bounded inline disclosure and fullscreen entry-viewer line-capping helpers.

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use crate::render::transcript_cache::{CachedActionHit, CachedCodeBlockHit};
use crate::render::wrapping::{ellipsis_str, truncate_to_width};
use crate::style::theme::Theme;

pub(crate) const INLINE_HEAD_LINES: usize = 8;
pub(crate) const INLINE_TAIL_LINES: usize = 6;
pub(crate) const INLINE_MAX_BODY_LINES: usize = 20;
pub(crate) const ENTRY_VIEWER_MAX_LINES: usize = 50_000;

#[derive(Clone)]
pub(super) struct BoundedBodySpec<'a> {
    pub(super) prefix: Span<'static>,
    pub(super) prefix_width: usize,
    pub(super) inner_width: u16,
    pub(super) pre_omitted: usize,
    pub(super) theme: &'a Theme,
    pub(super) ascii: bool,
    pub(super) show_action: bool,
}

pub(super) fn bound_inline_body_lines(
    out: &mut Vec<Line<'static>>,
    body_lines: Vec<Line<'static>>,
    code_hits: Option<&mut Vec<CachedCodeBlockHit>>,
    spec: &BoundedBodySpec<'_>,
) -> Option<CachedActionHit> {
    let base_out = out.len();
    let len = body_lines.len();
    if spec.pre_omitted == 0 && len <= INLINE_MAX_BODY_LINES {
        out.extend(body_lines);
        if let Some(hits) = code_hits {
            for hit in hits.iter_mut() {
                hit.row += base_out;
            }
        }
        return None;
    }

    let head_keep = INLINE_HEAD_LINES.min(len);
    let tail_keep = INLINE_TAIL_LINES.min(len.saturating_sub(head_keep));
    let tail_start = len - tail_keep;
    let visual_dropped = len.saturating_sub(head_keep + tail_keep);
    let omitted = spec.pre_omitted.saturating_add(visual_dropped);
    let total_lines = len.saturating_add(spec.pre_omitted);
    let inner_width = usize::from(spec.inner_width);
    let body_width = inner_width.saturating_sub(spec.prefix_width);

    let mut iter = body_lines.into_iter();
    out.extend(iter.by_ref().take(head_keep));

    let ellipsis = ellipsis_str(spec.ascii);
    let omitted_noun = crate::pluralize(omitted, "line", "lines");
    let omitted_text = format!("{ellipsis} {omitted} {omitted_noun} omitted");
    if body_width > 0 {
        let fitted = truncate_to_width(&omitted_text, body_width, spec.ascii);
        out.push(prefixed_span_line(
            &spec.prefix,
            Span::styled(fitted, spec.theme.chrome.muted),
        ));
    } else {
        let fitted = truncate_to_width(&omitted_text, inner_width, spec.ascii);
        out.push(Line::from(Span::styled(fitted, spec.theme.chrome.muted)));
    }

    out.extend(iter.skip(visual_dropped));

    if let Some(hits) = code_hits {
        hits.retain_mut(|hit| {
            if hit.row < head_keep {
                hit.row += base_out;
                true
            } else if hit.row >= tail_start {
                hit.row = base_out + head_keep + 1 + (hit.row - tail_start);
                true
            } else {
                false
            }
        });
    }

    if spec.show_action && body_width > 0 {
        let total_noun = crate::pluralize(total_lines, "line", "lines");
        let label = truncate_to_width(
            &format!("[Show all {total_lines} {total_noun}]"),
            body_width,
            spec.ascii,
        );
        let label_w = label.width();
        if label_w > 0 {
            let action_row = out.len();
            out.push(prefixed_span_line(
                &spec.prefix,
                Span::styled(label, spec.theme.markdown.link),
            ));
            return Some(CachedActionHit {
                row: action_row,
                col_offset: spec.prefix_width,
                width: label_w,
            });
        }
    }

    None
}

/// Selects the head and tail items when `inline_bounded` is true and the count exceeds
/// `INLINE_MAX_BODY_LINES`, returning `(selected_pairs, skipped_count)` where each pair holds
/// `(original_index, item)`.
pub(super) fn slice_inline_head_tail<'a, T>(
    iter: impl DoubleEndedIterator<Item = T> + Clone + 'a,
    inline_bounded: bool,
) -> (Vec<(usize, T)>, usize) {
    let total = iter.clone().count();
    if inline_bounded && total > INLINE_MAX_BODY_LINES {
        let tail_start = total - INLINE_TAIL_LINES;
        let mut tail: Vec<T> = iter.clone().rev().take(INLINE_TAIL_LINES).collect();
        tail.reverse();
        let pairs = iter
            .take(INLINE_HEAD_LINES)
            .enumerate()
            .chain(
                tail.into_iter()
                    .enumerate()
                    .map(|(offset, item)| (tail_start + offset, item)),
            )
            .collect();
        (pairs, total - INLINE_HEAD_LINES - INLINE_TAIL_LINES)
    } else {
        (iter.enumerate().collect(), 0)
    }
}

pub(super) fn push_capped_lines<T>(
    out: &mut Vec<Line<'static>>,
    mut items: impl Iterator<Item = T>,
    max_lines: usize,
    theme: &Theme,
    width: u16,
    ascii: bool,
    mut push_item: impl FnMut(&mut Vec<Line<'static>>, T),
) {
    let mut remaining = 0usize;
    for item in items.by_ref() {
        if out.len() >= max_lines {
            remaining = 1 + items.count();
            break;
        }
        push_item(out, item);
    }
    let wrapped_overflow = out.len().saturating_sub(max_lines);
    let total_remaining = remaining.saturating_add(wrapped_overflow);
    if total_remaining > 0 {
        out.truncate(max_lines);
        push_viewer_cap_notice(out, total_remaining, theme, width, ascii);
    }
}

pub(super) fn finalize_viewer_cap(
    out: &mut Vec<Line<'static>>,
    max_lines: usize,
    extra_omitted: usize,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    if extra_omitted > 0 {
        let overflow = out.len().saturating_sub(max_lines);
        out.truncate(max_lines);
        push_viewer_cap_notice(
            out,
            extra_omitted.saturating_add(overflow),
            theme,
            width,
            ascii,
        );
    } else {
        cap_viewer_lines(out, max_lines, theme, width, ascii);
    }
}

pub(super) fn cap_viewer_lines(
    out: &mut Vec<Line<'static>>,
    max_lines: usize,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    if out.len() > max_lines {
        let remaining = out.len() - max_lines;
        out.truncate(max_lines);
        push_viewer_cap_notice(out, remaining, theme, width, ascii);
    }
}

pub(super) fn push_viewer_cap_notice(
    out: &mut Vec<Line<'static>>,
    remaining: usize,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let ellipsis = ellipsis_str(ascii);
    let noun = crate::pluralize(remaining, "line", "lines");
    let text = format!("{ellipsis} +{remaining} more {noun} (press c to copy full content)");
    let fitted = truncate_to_width(&text, usize::from(width), ascii);
    out.push(Line::from(Span::styled(fitted, theme.chrome.muted)));
}

fn prefixed_span_line(prefix: &Span<'static>, body: Span<'static>) -> Line<'static> {
    if prefix.content.is_empty() {
        Line::from(body)
    } else {
        Line::from(vec![prefix.clone(), body])
    }
}
