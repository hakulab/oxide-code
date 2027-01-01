//! Plain-style statusline renderer.

use unicode_width::UnicodeWidthStr as _;

use super::{
    BarLayout, CollectedSlot, RenderContext, RenderedBar, RenderedSegment, SegmentSlot, render_bar,
    render_label_spans, render_text_segment, transparent_bar_style,
};
use crate::color::StyledSpan;
use crate::config::{StatusLineConfig, StatusLineRow};
use crate::protocol::ResolvedTheme;

pub(super) fn render_plain_bar(
    config: &StatusLineConfig,
    row: &StatusLineRow,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let bar_style = transparent_bar_style(theme);
    let layout = BarLayout {
        sep_width: ctx.separator.width(),
        min_gap: 2,
        gap_style: bar_style,
        pad_fill: None,
    };
    render_bar(
        row,
        ctx,
        layout,
        |segment| {
            let (label, compact_label, payload) =
                render_text_segment(segment, config, ctx, theme, "Ctx: ")?;
            let overhead = payload
                .secondary
                .as_ref()
                .map_or(0, |sec| 1 + sec.label.width());
            Some(CollectedSlot {
                label,
                compact_label,
                overhead,
                payload,
            })
        },
        |slot| {
            if slot.payload.secondary.take().is_some() {
                slot.overhead = 0;
                true
            } else {
                false
            }
        },
        |slots, _side| build_plain_side(slots, ctx, theme),
    )
}

fn build_plain_side(
    slots: &[SegmentSlot<RenderedSegment>],
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let bar_style = transparent_bar_style(theme);
    let sep_style = bar_style.patch(theme.muted);
    let mut bar = RenderedBar::default();
    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            bar.push_span(StyledSpan::styled(ctx.separator.to_owned(), sep_style));
        }
        let payload = &slot.payload;
        let base_style = if payload.ansi_spans.is_empty() {
            let mut slot_style = payload.style;
            if payload.override_style.and_then(|s| s.bg).is_none() {
                slot_style.bg = None;
            }
            bar_style.patch(slot_style)
        } else {
            bar_style
        };
        let label_spans = render_label_spans(
            &slot.label,
            &payload.ansi_spans,
            base_style,
            payload.override_style,
        );
        bar.push_region(slot.action.as_ref(), |bar| {
            bar.extend_spans(label_spans);
        });
        if let Some(secondary) = &payload.secondary {
            let secondary_style = bar_style.patch(theme.muted);
            bar.push_span(StyledSpan::styled(" ", bar_style));
            bar.push_region(secondary.action.as_ref(), |bar| {
                bar.push_span(StyledSpan::styled(secondary.label.clone(), secondary_style));
            });
        }
    }
    bar
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::render_statusline_line;
    use super::super::tests::{sample_input, strip_ansi};
    use crate::color::parse_ansi_spans;
    use crate::config::{StatusLineConfig, StatusLineStyle, StatusSegment};

    #[test]
    fn plain_mode_snapshot_uses_transparent_background() {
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
            @"Test Model · ◔ 21% · bash                 EXPANDED"
        );

        let spans = parse_ansi_spans(&line);
        assert!(
            spans.iter().all(|s| s.style.bg.is_none()),
            "plain-mode spans should stay transparent: {spans:?}"
        );
    }
}
