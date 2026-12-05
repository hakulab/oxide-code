//! Powerline-style statusline renderer.

use ox_core::config::StatusLineConfig;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::plain::{SegmentRenderCtx, render_segment};
use super::{
    FitBudget, RightAlignOpts, SegmentSlot, StatusContext, append_right_aligned, contrast_fg_for,
    fit_status_segments, segment_can_truncate, segment_drop_priority,
};
use crate::style::theme::Theme;

pub(super) fn render_powerline_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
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

    let left_items: Vec<Span<'static>> = left_slots
        .into_iter()
        .map(|slot| Span::styled(slot.label, slot.payload))
        .collect();
    let right_items: Vec<Span<'static>> = right_slots
        .into_iter()
        .map(|slot| Span::styled(slot.label, slot.payload))
        .collect();

    let left_chevron = if ctx.ascii { ">" } else { "\u{e0b0}" };
    let right_chevron = if ctx.ascii { "<" } else { "\u{e0b2}" };

    let min_gap = usize::from(!left_items.is_empty());
    let mut spans = build_powerline_left(&left_items, left_chevron, theme);
    let right_spans = build_powerline_right(&right_items, right_chevron, theme);
    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap,
            gap_style: Some(theme.chrome.status_bar),
        },
    );

    Line::from(spans)
}

fn collect_powerline_slots(
    segments: &[ox_core::config::StatusSegment],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<SegmentSlot<Style>> {
    segments
        .iter()
        .filter_map(|segment| {
            let span = render_segment(segment, seg_ctx)?;
            Some(SegmentSlot {
                label: span.content.into_owned(),
                overhead: 3,
                can_truncate: segment_can_truncate(segment),
                drop_priority: segment_drop_priority(segment),
                payload: span.style,
            })
        })
        .collect()
}

fn powerline_pill_style(index: usize, theme: &Theme) -> Style {
    if index.is_multiple_of(2) {
        theme.overlay.selected
    } else {
        theme.chrome.status_bar
    }
}

fn apply_pill_bg(span: &Span<'static>, pill_style: Style, theme: &Theme) -> Span<'static> {
    let mut style = match pill_style.bg {
        Some(bg) => span.style.bg(bg),
        None => span.style,
    };
    if let Some(bg) = pill_style.bg
        && pill_style.bg == theme.overlay.selected.bg
    {
        style = style.fg(contrast_fg_for(bg, theme.overlay.selected.fg));
    }
    Span::styled(span.content.clone(), style)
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

fn build_powerline_left(
    items: &[Span<'static>],
    chevron: &'static str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let pill = powerline_pill_style(idx, theme);
        let next_bg = if idx + 1 < items.len() {
            powerline_pill_style(idx + 1, theme)
        } else {
            theme.chrome.status_bar
        };
        out.push(Span::styled(" ", pill));
        out.push(apply_pill_bg(item, pill, theme));
        out.push(Span::styled(" ", pill));
        out.push(Span::styled(chevron, chevron_style(pill, next_bg)));
    }
    out
}

fn build_powerline_right(
    items: &[Span<'static>],
    chevron: &'static str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let pill = powerline_pill_style(idx, theme);
        let prev_bg = if idx > 0 {
            powerline_pill_style(idx - 1, theme)
        } else {
            theme.chrome.status_bar
        };
        out.push(Span::styled(chevron, chevron_style(pill, prev_bg)));
        out.push(Span::styled(" ", pill));
        out.push(apply_pill_bg(item, pill, theme));
        out.push(Span::styled(" ", pill));
    }
    out
}
