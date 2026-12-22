//! Plain-style statusline renderer.

use unicode_width::UnicodeWidthStr as _;

use super::{
    BarLayout, RenderContext, RenderedBar, RenderedSegment, SegmentSlot, push_row0_region,
    render_bar, render_label_spans, render_text_segment, segment_action,
};
use crate::color::StyledSpan;
use crate::config::StatusLineConfig;
use crate::protocol::ResolvedTheme;

pub(super) fn render_plain_bar(
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let layout = BarLayout {
        available: usize::from(ctx.width).saturating_sub(2),
        sep_width: ctx.separator.width(),
        min_gap: 2,
        leading_pad: true,
        trailing_pad: 1,
        gap_style: theme.status_bar,
        pad_fill: Some(theme.status_bar),
    };
    render_bar(
        config,
        ctx,
        layout,
        |segment| {
            let (label, payload) =
                render_text_segment(segment, config.context_thresholds, ctx, theme)?;
            Some(SegmentSlot {
                label,
                overhead: 0,
                priority: segment.effective_priority(),
                action: segment_action(&segment.kind),
                payload,
            })
        },
        |slots, _side| build_plain_spans(slots, ctx, theme),
    )
}

fn build_plain_spans(
    slots: &[SegmentSlot<RenderedSegment>],
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let bar_style = theme.status_bar;
    let sep_style = bar_style.patch(theme.muted);
    let sep_width = ctx.separator.width();
    let mut out = Vec::new();
    let mut regions = Vec::new();
    let mut col = 0usize;
    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            out.push(StyledSpan::styled(ctx.separator.to_owned(), sep_style));
            col += sep_width;
        }
        let start_col = col;
        let payload = &slot.payload;
        let base_style = if payload.ansi_spans.is_empty() {
            bar_style.patch(payload.style)
        } else {
            bar_style
        };
        let label_spans = render_label_spans(
            &slot.label,
            &payload.ansi_spans,
            base_style,
            payload.override_style,
        );
        let label_width: usize = label_spans.iter().map(StyledSpan::width).sum();
        out.extend(label_spans);
        push_row0_region(&mut regions, start_col, label_width, slot.action.as_ref());
        col += label_width;
    }
    RenderedBar {
        spans: out,
        regions,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::render_statusline_line;
    use super::super::tests::{sample_input, strip_ansi};
    use crate::color::{parse_ansi_spans, rgb};
    use crate::config::{StatusLineConfig, StatusLineStyle, StatusSegment};

    #[test]
    fn plain_mode_snapshot_and_full_row_background_padding() {
        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::model(),
                StatusSegment::context(),
                StatusSegment::status(),
            ],
            vec![StatusSegment::expanded()],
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
        let status_bar_bg = Some(rgb(0x31, 0x32, 0x44));
        assert!(
            spans.iter().all(|s| s.style.bg == status_bar_bg),
            "every plain-mode span should carry status_bar.bg: {spans:?}"
        );
    }
}
