//! Plain-style statusline renderer.

use ox_core::config::{ContextThresholds, StatusLineConfig, StatusSegment, StatusSegmentRef};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::{
    FitBudget, RightAlignOpts, SegmentSlot, StatusContext, StatusHitSpan, append_right_aligned,
    context_tier_style, fit_status_segments, format_tokens_k, has_explicit_color,
    parse_command_output, render_label_spans, resolved_segment_override, segment_can_truncate,
    segment_drop_priority, segment_interactive, shift_hit_spans,
};
use crate::app::AppStatus;
use crate::style::theme::Theme;

pub(super) struct SegmentRenderCtx<'a> {
    pub(super) thresholds: ContextThresholds,
    pub(super) ctx: &'a StatusContext<'a>,
    pub(super) theme: &'a Theme,
}

pub(super) struct RenderedSegment {
    pub(super) label: String,
    pub(super) style: Style,
    pub(super) override_style: Option<Style>,
    pub(super) ansi_spans: Vec<Span<'static>>,
}

pub(super) fn render_plain_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (Line<'static>, Vec<StatusHitSpan>) {
    let seg_ctx = SegmentRenderCtx {
        thresholds: config.context_thresholds,
        ctx,
        theme,
    };
    let mut left_slots = collect_plain_slots(&config.left, &seg_ctx);
    let mut right_slots = collect_plain_slots(&config.right, &seg_ctx);
    fit_status_segments(
        &mut left_slots,
        &mut right_slots,
        FitBudget {
            available: usize::from(ctx.width).saturating_sub(2),
            sep_width: ctx.separator.width(),
            min_gap: 2,
            ascii: ctx.ascii,
        },
    );

    let (left_spans, mut left_hits) = build_plain_spans(&left_slots, &seg_ctx);
    let (right_spans, mut right_hits) = build_plain_spans(&right_slots, &seg_ctx);
    if left_spans.is_empty() && right_spans.is_empty() {
        return (Line::default(), Vec::new());
    }

    let min_gap = if left_spans.is_empty() { 0 } else { 2 };
    let mut spans = Vec::with_capacity(left_spans.len() + 1);
    spans.push(Span::raw(" "));
    shift_hit_spans(&mut left_hits, 1);
    spans.extend(left_spans);

    let right_start = append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 1,
            min_gap,
            gap_style: None,
        },
    );
    shift_hit_spans(&mut right_hits, right_start);
    left_hits.extend(right_hits);

    (Line::from(spans), left_hits)
}

fn collect_plain_slots(
    segments: &[StatusSegment],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<SegmentSlot<RenderedSegment>> {
    segments
        .iter()
        .filter_map(|segment| {
            let rendered = render_segment(segment, seg_ctx)?;
            Some(SegmentSlot {
                label: rendered.label.clone(),
                overhead: 0,
                can_truncate: segment_can_truncate(segment),
                drop_priority: segment_drop_priority(segment),
                interactive: segment_interactive(segment),
                payload: rendered,
            })
        })
        .collect()
}

fn build_plain_spans(
    slots: &[SegmentSlot<RenderedSegment>],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> (Vec<Span<'static>>, Vec<StatusHitSpan>) {
    let sep_width = seg_ctx.ctx.separator.width();
    let mut out = Vec::new();
    let mut hits = Vec::new();
    let mut col = 0usize;
    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            out.push(Span::styled(
                seg_ctx.ctx.separator.to_owned(),
                seg_ctx.theme.chrome.muted,
            ));
            col += sep_width;
        }
        let width = slot.label.width();
        if let Some(target) = slot.interactive {
            hits.push(StatusHitSpan {
                col: u16::try_from(col).unwrap_or(u16::MAX),
                width: u16::try_from(width).unwrap_or(u16::MAX),
                target,
            });
        }
        let payload = &slot.payload;
        let base_style = if payload.ansi_spans.is_empty() {
            payload.style
        } else {
            Style::default()
        };
        let modifier_override = (!payload.ansi_spans.is_empty())
            .then_some(payload.override_style)
            .flatten();
        out.extend(render_label_spans(
            &slot.label,
            &payload.ansi_spans,
            base_style,
            modifier_override,
        ));
        col += width;
    }
    (out, hits)
}

pub(super) fn render_segment(
    segment: &StatusSegment,
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Option<RenderedSegment> {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;
    let override_style = resolved_segment_override(segment, theme);
    let (label, default_style, ansi_spans) = match segment.kind_ref() {
        StatusSegmentRef::Model => {
            let mut style = Style::default().add_modifier(Modifier::BOLD);
            if let Some(fg) = theme
                .chrome
                .border_focused
                .fg
                .or(theme.chrome.status_bar.fg)
            {
                style = style.fg(fg);
            }
            (ctx.model_display.to_owned(), style, Vec::new())
        }

        StatusSegmentRef::Context => {
            let span = render_context_segment(seg_ctx);
            (span.content.into_owned(), span.style, Vec::new())
        }

        StatusSegmentRef::Expanded => {
            if !ctx.expanded {
                return None;
            }
            ("expanded".to_owned(), theme.chrome.muted, Vec::new())
        }

        StatusSegmentRef::Status => match ctx.status {
            AppStatus::Idle => return None,
            AppStatus::Thinking => ("thinking".to_owned(), theme.tool.running, Vec::new()),
            AppStatus::Streaming => ("streaming".to_owned(), theme.tool.ok, Vec::new()),
            AppStatus::RunningTool(name) => (name.clone(), theme.tool.running, Vec::new()),
        },

        StatusSegmentRef::Command(cmd) => {
            let output = ctx.command_outputs.get(cmd)?;
            let (plain, raw_spans) = parse_command_output(output)?;
            let ansi_spans = if has_explicit_color(override_style) {
                Vec::new()
            } else {
                raw_spans
            };
            (plain, Style::default(), ansi_spans)
        }
    };
    let style = match override_style {
        Some(ov) => default_style.patch(ov),
        None => default_style,
    };
    Some(RenderedSegment {
        label,
        style,
        override_style,
        ansi_spans,
    })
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
