//! Plain-style statusline renderer.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use ox_core::config::{ContextThresholds, StatusLineConfig, StatusSegment};

use crate::app::AppStatus;
use crate::style::theme::Theme;

use super::{
    RightAlignOpts, StatusContext, append_right_aligned, context_tier_style, format_tokens_k,
};

pub(super) struct SegmentRenderCtx<'a> {
    pub(super) thresholds: ContextThresholds,
    pub(super) ctx: &'a StatusContext<'a>,
    pub(super) theme: &'a Theme,
    pub(super) separator: &'a str,
}

pub(super) fn render_plain_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let seg_ctx = SegmentRenderCtx {
        thresholds: config.context_thresholds,
        ctx,
        theme,
        separator: ctx.separator,
    };
    let left_spans = render_segments(&config.left, &seg_ctx);
    let right_spans = render_segments(&config.right, &seg_ctx);
    if left_spans.is_empty() && right_spans.is_empty() {
        return Line::default();
    }

    let mut spans = Vec::with_capacity(left_spans.len() + 1);
    spans.push(Span::raw(" "));
    spans.extend(left_spans);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 1,
            min_gap: 2,
            gap_style: None,
        },
    );

    Line::from(spans)
}

fn render_segments(
    segments: &[StatusSegment],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut first = true;

    for segment in segments {
        let Some(span) = render_segment(segment, seg_ctx) else {
            continue;
        };
        if !first {
            out.push(Span::styled(
                seg_ctx.separator.to_owned(),
                seg_ctx.theme.chrome.muted,
            ));
        }
        out.push(span);
        first = false;
    }

    out
}

pub(super) fn render_segment(
    segment: &StatusSegment,
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Option<Span<'static>> {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;
    match segment {
        StatusSegment::Model => {
            let mut style = Style::default().add_modifier(Modifier::BOLD);
            if let Some(fg) = theme
                .chrome
                .border_focused
                .fg
                .or(theme.chrome.status_bar.fg)
            {
                style = style.fg(fg);
            }
            Some(Span::styled(ctx.model_display.to_owned(), style))
        }

        StatusSegment::Context => Some(render_context_segment(seg_ctx)),

        StatusSegment::Expanded => ctx
            .expanded
            .then(|| Span::styled("expanded", theme.chrome.muted)),

        StatusSegment::Status => match ctx.status {
            AppStatus::Idle => None,
            AppStatus::Thinking => Some(Span::styled("thinking", theme.tool.running)),
            AppStatus::Streaming => Some(Span::styled("streaming", theme.tool.ok)),
            AppStatus::RunningTool(name) => Some(Span::styled(name.clone(), theme.tool.running)),
        },

        StatusSegment::Command(cmd) => {
            let output = ctx.command_outputs.get(cmd)?;
            let first_line = output.lines().next().unwrap_or_default().trim();
            if first_line.is_empty() {
                None
            } else {
                Some(Span::raw(first_line.to_owned()))
            }
        }
    }
}

fn render_context_segment(seg_ctx: &SegmentRenderCtx<'_>) -> Span<'static> {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;
    let used_label = format_tokens_k(ctx.used_tokens);

    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let style = context_tier_style(pct, seg_ctx.thresholds, theme);
        Span::styled(format!("Ctx: {pct}%"), style)
    } else {
        Span::styled(format!("Ctx: {used_label}"), theme.chrome.status_bar)
    }
}
