//! Tier 1 bounded inline disclosure and Tier 2 viewer cap helpers.

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::transcript::RawCodeBlockHit;
use crate::render::wrapping::truncate_to_width;
use crate::style::theme::Theme;

pub(crate) const INLINE_HEAD_LINES: usize = 8;
pub(crate) const INLINE_TAIL_LINES: usize = 6;
pub(crate) const INLINE_MAX_BODY_LINES: usize = 20;
pub(crate) const ENTRY_VIEWER_MAX_LINES: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderedActionHit {
    pub(crate) raw_line: usize,
    pub(crate) col_offset: usize,
    pub(crate) width: usize,
}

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
    code_hits: Option<&mut Vec<RawCodeBlockHit>>,
    spec: &BoundedBodySpec<'_>,
) -> Option<RenderedActionHit> {
    let base_out = out.len();
    let len = body_lines.len();
    if spec.pre_omitted == 0 && len <= INLINE_MAX_BODY_LINES {
        out.extend(body_lines);
        if let Some(hits) = code_hits {
            for hit in hits.iter_mut() {
                hit.raw_line += base_out;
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

    let ellipsis = if spec.ascii { "..." } else { "…" };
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
            if hit.raw_line < head_keep {
                hit.raw_line += base_out;
                true
            } else if hit.raw_line >= tail_start {
                hit.raw_line = base_out + head_keep + 1 + (hit.raw_line - tail_start);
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
            return Some(RenderedActionHit {
                raw_line: action_row,
                col_offset: spec.prefix_width,
                width: label_w,
            });
        }
    }

    None
}

pub(super) fn push_viewer_cap_notice(
    out: &mut Vec<Line<'static>>,
    remaining: usize,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let ellipsis = if ascii { "..." } else { "…" };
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
