//! Powerline-style statusline renderer.

use ox_core::config::StatusLineConfig;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::plain::{RenderedSegment, SegmentRenderCtx, render_segment};
use super::{
    FitBudget, RightAlignOpts, SegmentSlot, StatusContext, StatusHitSpan, append_right_aligned,
    contrast_fg_for, fit_status_segments, render_label_spans, segment_can_truncate,
    segment_drop_priority, segment_interactive, shift_hit_spans,
};
use crate::style::theme::Theme;

pub(super) fn render_powerline_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (Line<'static>, Vec<StatusHitSpan>) {
    let seg_ctx = SegmentRenderCtx {
        thresholds: config.context_thresholds,
        ctx,
        theme,
    };
    let mut left_slots = collect_powerline_slots(&config.left, &seg_ctx);
    let mut right_slots = collect_powerline_slots(&config.right, &seg_ctx);
    fit_status_segments(
        &mut left_slots,
        &mut right_slots,
        FitBudget {
            available: usize::from(ctx.width),
            sep_width: 0,
            min_gap: 1,
            ascii: ctx.ascii,
        },
    );

    let left_chevron = if ctx.ascii { ">" } else { "\u{e0b0}" };
    let right_chevron = if ctx.ascii { "<" } else { "\u{e0b2}" };

    let min_gap = usize::from(!left_slots.is_empty());
    let (mut spans, mut left_hits) = build_powerline_left(&left_slots, left_chevron, theme);
    let (right_spans, mut right_hits) = build_powerline_right(&right_slots, right_chevron, theme);
    let right_start = append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap,
            gap_style: Some(theme.chrome.status_bar),
        },
    );
    shift_hit_spans(&mut right_hits, right_start);
    left_hits.extend(right_hits);

    (Line::from(spans), left_hits)
}

fn collect_powerline_slots(
    segments: &[ox_core::config::StatusSegment],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<SegmentSlot<RenderedSegment>> {
    segments
        .iter()
        .filter_map(|segment| {
            let rendered = render_segment(segment, seg_ctx)?;
            Some(SegmentSlot {
                label: rendered.label.clone(),
                overhead: 3,
                can_truncate: segment_can_truncate(segment),
                drop_priority: segment_drop_priority(segment),
                interactive: segment_interactive(segment),
                payload: rendered,
            })
        })
        .collect()
}

fn build_powerline_left(
    slots: &[SegmentSlot<RenderedSegment>],
    chevron: &'static str,
    theme: &Theme,
) -> (Vec<Span<'static>>, Vec<StatusHitSpan>) {
    let chevron_w = chevron.width();
    let mut out = Vec::new();
    let mut hits = Vec::new();
    let mut col = 0usize;
    for (idx, slot) in slots.iter().enumerate() {
        let start_col = col;
        let pill = slot_pill_style(idx, slot, theme);
        let next_bg = if idx + 1 < slots.len() {
            slot_pill_style(idx + 1, &slots[idx + 1], theme)
        } else {
            theme.chrome.status_bar
        };
        let item_w = slot.label.width();
        out.push(Span::styled(" ", pill));
        out.extend(build_powerline_content(slot, pill, theme));
        out.push(Span::styled(" ", pill));
        out.push(Span::styled(chevron, chevron_style(pill, next_bg)));
        let total_w = item_w + 2 + chevron_w;
        if let Some(target) = slot.interactive {
            hits.push(StatusHitSpan {
                col: u16::try_from(start_col).unwrap_or(u16::MAX),
                width: u16::try_from(total_w).unwrap_or(u16::MAX),
                target,
            });
        }
        col += total_w;
    }
    (out, hits)
}

fn build_powerline_right(
    slots: &[SegmentSlot<RenderedSegment>],
    chevron: &'static str,
    theme: &Theme,
) -> (Vec<Span<'static>>, Vec<StatusHitSpan>) {
    let chevron_w = chevron.width();
    let mut out = Vec::new();
    let mut hits = Vec::new();
    let mut col = 0usize;
    for (idx, slot) in slots.iter().enumerate() {
        let start_col = col;
        let pill = slot_pill_style(idx, slot, theme);
        let prev_bg = if idx > 0 {
            slot_pill_style(idx - 1, &slots[idx - 1], theme)
        } else {
            theme.chrome.status_bar
        };
        let item_w = slot.label.width();
        out.push(Span::styled(chevron, chevron_style(pill, prev_bg)));
        out.push(Span::styled(" ", pill));
        out.extend(build_powerline_content(slot, pill, theme));
        out.push(Span::styled(" ", pill));
        let total_w = chevron_w + item_w + 2;
        if let Some(target) = slot.interactive {
            hits.push(StatusHitSpan {
                col: u16::try_from(start_col).unwrap_or(u16::MAX),
                width: u16::try_from(total_w).unwrap_or(u16::MAX),
                target,
            });
        }
        col += total_w;
    }
    (out, hits)
}

fn slot_pill_style(index: usize, slot: &SegmentSlot<RenderedSegment>, theme: &Theme) -> Style {
    let mut pill = powerline_pill_style(index, theme);
    if let Some(bg) = slot.payload.override_style.and_then(|s| s.bg) {
        pill = pill.bg(bg);
    }
    pill
}

fn powerline_pill_style(index: usize, theme: &Theme) -> Style {
    if index.is_multiple_of(2) {
        theme.overlay.selected
    } else {
        theme.chrome.status_bar
    }
}

fn build_powerline_content(
    slot: &SegmentSlot<RenderedSegment>,
    pill_style: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let payload = &slot.payload;
    let content_style = resolve_powerline_content_style(payload, pill_style, theme);
    let modifier_override = (!payload.ansi_spans.is_empty())
        .then_some(payload.override_style)
        .flatten();
    render_label_spans(
        &slot.label,
        &payload.ansi_spans,
        content_style,
        modifier_override,
    )
}

fn resolve_powerline_content_style(
    payload: &RenderedSegment,
    pill_style: Style,
    theme: &Theme,
) -> Style {
    let mut style = match pill_style.bg {
        Some(bg) => payload.style.bg(bg),
        None => payload.style,
    };
    let explicit_foreground = payload.override_style.is_some_and(|s| s.fg.is_some());
    let explicit_background = payload.override_style.is_some_and(|s| s.bg.is_some());
    if !explicit_foreground && let Some(bg) = pill_style.bg {
        if explicit_background {
            style = style.fg(contrast_fg_for(bg, None));
        } else if pill_style.bg == theme.overlay.selected.bg {
            style = style.fg(contrast_fg_for(bg, theme.overlay.selected.fg));
        }
    }
    style
}

fn chevron_style(from_style: Style, to_style: Style) -> Style {
    let mut style = Style::default();
    if let Some(fg) = from_style.bg {
        style = style.fg(fg);
    }
    if let Some(bg) = to_style.bg {
        style = style.bg(bg);
    }
    style
}
