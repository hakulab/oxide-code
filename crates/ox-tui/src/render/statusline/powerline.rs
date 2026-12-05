//! Powerline-style statusline renderer.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use ox_core::config::StatusLineConfig;

use crate::style::theme::Theme;

use super::plain::{SegmentRenderCtx, render_segment};
use super::{RightAlignOpts, StatusContext, append_right_aligned, contrast_fg_for};

pub(super) fn render_powerline_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let seg_ctx = SegmentRenderCtx {
        thresholds: config.context_thresholds,
        ctx,
        theme,
        separator: "",
    };
    let left_items: Vec<Span<'static>> = config
        .left
        .iter()
        .filter_map(|seg| render_segment(seg, &seg_ctx))
        .collect();
    let right_items: Vec<Span<'static>> = config
        .right
        .iter()
        .filter_map(|seg| render_segment(seg, &seg_ctx))
        .collect();

    let left_chevron = if ctx.ascii { ">" } else { "\u{e0b0}" };
    let right_chevron = if ctx.ascii { "<" } else { "\u{e0b2}" };

    let mut spans = build_powerline_left(&left_items, left_chevron, theme);
    let right_spans = build_powerline_right(&right_items, right_chevron, theme);
    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap: 1,
            gap_style: Some(theme.chrome.status_bar),
        },
    );

    Line::from(spans)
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
