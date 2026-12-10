//! Plain-style statusline renderer.

use unicode_width::UnicodeWidthStr as _;

use super::{
    FitBudget, ParsedStatus, RenderContext, RightAlignOpts, SegmentSlot, append_right_aligned,
    context_tier_style, fit_status_segments, format_tokens_k, has_explicit_color, pad_to_width,
    parse_command_output, render_label_spans, resolved_segment_override,
};
use crate::color::{Modifiers, Style, StyledSpan};
use crate::config::{ContextThresholds, StatusLineConfig, StatusSegment, StatusSegmentRef};
use crate::protocol::ResolvedTheme;

pub(super) struct SegmentRenderCtx<'a> {
    pub(super) thresholds: ContextThresholds,
    pub(super) ctx: &'a RenderContext<'a>,
    pub(super) theme: &'a ResolvedTheme,
}

pub(super) struct RenderedSegment {
    pub(super) style: Style,
    pub(super) override_style: Option<Style>,
    pub(super) ansi_spans: Vec<StyledSpan>,
}

pub(super) fn render_plain_bar(
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Vec<StyledSpan> {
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

    let left_spans = build_plain_spans(&left_slots, &seg_ctx);
    let right_spans = build_plain_spans(&right_slots, &seg_ctx);
    if left_spans.is_empty() && right_spans.is_empty() {
        let mut empty = Vec::new();
        pad_to_width(&mut empty, ctx.width, theme.status_bar);
        return empty;
    }

    let min_gap = if left_spans.is_empty() { 0 } else { 2 };
    let mut spans = Vec::with_capacity(left_spans.len() + 2);
    spans.push(StyledSpan::styled(" ", theme.status_bar));
    spans.extend(left_spans);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 1,
            min_gap,
            gap_style: Some(theme.status_bar),
        },
    );
    pad_to_width(&mut spans, ctx.width, theme.status_bar);

    spans
}

fn collect_plain_slots(
    segments: &[StatusSegment],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<SegmentSlot<RenderedSegment>> {
    segments
        .iter()
        .filter_map(|segment| {
            let (label, payload) = render_segment(segment, seg_ctx)?;
            Some(SegmentSlot {
                label,
                overhead: 0,
                priority: segment.effective_priority(),
                payload,
            })
        })
        .collect()
}

fn build_plain_spans(
    slots: &[SegmentSlot<RenderedSegment>],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<StyledSpan> {
    let bar_style = seg_ctx.theme.status_bar;
    let sep_style = bar_style.patch(seg_ctx.theme.muted);
    let mut out = Vec::new();
    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            out.push(StyledSpan::styled(
                seg_ctx.ctx.separator.to_owned(),
                sep_style,
            ));
        }
        let payload = &slot.payload;
        let base_style = if payload.ansi_spans.is_empty() {
            bar_style.patch(payload.style)
        } else {
            bar_style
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
    }
    out
}

pub(super) fn render_segment(
    segment: &StatusSegment,
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Option<(String, RenderedSegment)> {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;
    let override_style = resolved_segment_override(segment, theme);
    let (label, default_style, ansi_spans) = match segment.kind_ref() {
        StatusSegmentRef::Model => {
            let mut style = Style::default().add_modifier(Modifiers::BOLD);
            if let Some(fg) = theme.border_focused.fg.or(theme.status_bar.fg) {
                style = style.fg(fg);
            }
            (ctx.model_display.to_owned(), style, Vec::new())
        }

        StatusSegmentRef::Context => {
            let span = render_context_segment(seg_ctx);
            (span.text, span.style, Vec::new())
        }

        StatusSegmentRef::Expanded => {
            if !ctx.expanded {
                return None;
            }
            ("expanded".to_owned(), theme.muted, Vec::new())
        }

        StatusSegmentRef::Status => match ctx.status {
            ParsedStatus::Idle => return None,
            ParsedStatus::Thinking => ("thinking".to_owned(), theme.tool_running, Vec::new()),
            ParsedStatus::Streaming => ("streaming".to_owned(), theme.tool_ok, Vec::new()),
            ParsedStatus::RunningTool(name) => (name.to_owned(), theme.tool_running, Vec::new()),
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
    Some((
        label,
        RenderedSegment {
            style,
            override_style,
            ansi_spans,
        },
    ))
}

fn render_context_segment(seg_ctx: &SegmentRenderCtx<'_>) -> StyledSpan {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;

    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let style = context_tier_style(pct, seg_ctx.thresholds, theme);
        StyledSpan::styled(format!("Ctx: {pct}%"), style)
    } else {
        let used_label = format_tokens_k(ctx.used_tokens);
        StyledSpan::styled(format!("Ctx: {used_label}"), theme.status_bar)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::render_statusline_line;
    use super::super::tests::{sample_input, strip_ansi};
    use crate::color::{Color, parse_ansi_spans};
    use crate::config::{StatusLineConfig, StatusLineStyle, StatusSegment};

    #[test]
    fn plain_mode_snapshot_and_full_row_background_padding() {
        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::Model,
                StatusSegment::Context,
                StatusSegment::Status,
            ],
            vec![StatusSegment::Expanded],
        )
        .with_style(StatusLineStyle::Plain);
        let mut input = sample_input();
        input.status = "tool:bash".to_owned();
        input.width = 50;

        let line = render_statusline_line(&cfg, &input, &BTreeMap::new());
        let plain = strip_ansi(&line);
        assert_eq!(plain.width(), 50);
        assert_snapshot!(
            plain,
            @" Test Model · Ctx: 21% · bash            expanded "
        );

        let spans = parse_ansi_spans(&line);
        let status_bar_bg = Some(Color::Rgb(0x31, 0x32, 0x44));
        assert!(
            spans.iter().all(|s| s.style.bg == status_bar_bg),
            "every plain-mode span should carry status_bar.bg: {spans:?}"
        );
    }
}
