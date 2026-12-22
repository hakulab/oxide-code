//! Powerline-style statusline renderer.

use super::{
    BarLayout, RenderContext, RenderedBar, RenderedSegment, SegmentSlot, Side, push_row0_region,
    render_bar, render_label_spans, render_text_segment, segment_action,
};
use crate::color::{Style, StyledSpan, contrast_fg_for};
use crate::config::StatusLineConfig;
use crate::protocol::ResolvedTheme;

pub(super) fn render_powerline_bar(
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let (left_chevron, right_chevron) = if !ctx.ascii && ctx.nerd {
        ("\u{e0b0}", "\u{e0b2}")
    } else {
        (">", "<")
    };
    let layout = BarLayout {
        available: usize::from(ctx.width),
        sep_width: 0,
        min_gap: 1,
        leading_pad: false,
        trailing_pad: 0,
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
                overhead: 3,
                priority: segment.effective_priority(),
                action: segment_action(&segment.kind),
                payload,
            })
        },
        |slots, side| {
            let chevron = match side {
                Side::Left => left_chevron,
                Side::Right => right_chevron,
            };
            build_powerline_side(slots, side, chevron, theme)
        },
    )
}

fn build_powerline_side(
    slots: &[SegmentSlot<RenderedSegment>],
    side: Side,
    chevron: &'static str,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let mut out = Vec::new();
    let mut regions = Vec::new();
    let mut col = 0usize;
    for (idx, slot) in slots.iter().enumerate() {
        let pill = slot_pill_style(idx, slot, theme);
        let neighbor = match side {
            Side::Left => slots
                .get(idx + 1)
                .map(|next| slot_pill_style(idx + 1, next, theme)),
            Side::Right => idx
                .checked_sub(1)
                .map(|prev| slot_pill_style(prev, &slots[prev], theme)),
        }
        .unwrap_or(theme.status_bar);
        let cap = StyledSpan::styled(chevron, chevron_style(pill, neighbor));
        let cap_width = cap.width();
        let content_spans = build_powerline_content(slot, pill, theme);
        let body_width = 2 + content_spans.iter().map(StyledSpan::width).sum::<usize>();

        match side {
            Side::Left => {
                let start_col = col;
                out.push(StyledSpan::styled(" ", pill));
                out.extend(content_spans);
                out.push(StyledSpan::styled(" ", pill));
                out.push(cap);
                push_row0_region(&mut regions, start_col, body_width, slot.action.as_ref());
                col += body_width + cap_width;
            }
            Side::Right => {
                out.push(cap);
                let start_col = col + cap_width;
                out.push(StyledSpan::styled(" ", pill));
                out.extend(content_spans);
                out.push(StyledSpan::styled(" ", pill));
                push_row0_region(&mut regions, start_col, body_width, slot.action.as_ref());
                col += cap_width + body_width;
            }
        }
    }
    RenderedBar {
        spans: out,
        regions,
    }
}

fn slot_pill_style(
    index: usize,
    slot: &SegmentSlot<RenderedSegment>,
    theme: &ResolvedTheme,
) -> Style {
    let mut pill = powerline_pill_style(index, theme);
    if let Some(bg) = slot.payload.override_style.and_then(|s| s.bg) {
        pill = pill.bg(bg);
    }
    pill
}

const fn powerline_pill_style(index: usize, theme: &ResolvedTheme) -> Style {
    if index.is_multiple_of(2) {
        theme.selected
    } else {
        theme.status_bar
    }
}

const fn chevron_style(from_style: Style, to_style: Style) -> Style {
    let mut style = Style::new();
    if let Some(fg) = from_style.bg {
        style = style.fg(fg);
    }
    if let Some(bg) = to_style.bg {
        style = style.bg(bg);
    }
    style
}

fn build_powerline_content(
    slot: &SegmentSlot<RenderedSegment>,
    pill_style: Style,
    theme: &ResolvedTheme,
) -> Vec<StyledSpan> {
    let payload = &slot.payload;
    let content_style = resolve_powerline_content_style(payload, pill_style, theme);
    render_label_spans(
        &slot.label,
        &payload.ansi_spans,
        content_style,
        payload.override_style,
    )
}

fn resolve_powerline_content_style(
    payload: &RenderedSegment,
    pill_style: Style,
    theme: &ResolvedTheme,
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
        } else if pill_style.bg == theme.selected.bg {
            style = style.fg(contrast_fg_for(bg, theme.selected.fg));
        }
    }
    style
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use indoc::formatdoc;
    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::render_statusline_line;
    use super::super::tests::{assert_no_pua_chrome, sample_input, strip_ansi};
    use crate::config::{StatusLineConfig, StatusLineStyle};

    #[test]
    fn powerline_mode_snapshots_unicode_nerd_and_ascii_with_full_row_padding() {
        let cfg = StatusLineConfig::default().with_style(StatusLineStyle::Powerline);
        let input = sample_input();

        let unicode_line = render_statusline_line(&cfg, &input, &BTreeMap::new());
        let unicode_plain = strip_ansi(&unicode_line);
        assert_eq!(unicode_plain.width(), 50);
        assert_no_pua_chrome(&unicode_plain);

        let mut nerd_input = sample_input();
        nerd_input.glyphs.nerd = true;
        let nerd_line = render_statusline_line(&cfg, &nerd_input, &BTreeMap::new());
        let nerd_plain = strip_ansi(&nerd_line);
        assert_eq!(nerd_plain.width(), 50);

        let mut ascii_input = sample_input();
        ascii_input.glyphs.ascii = true;
        ascii_input.expanded = false;
        let ascii_line = render_statusline_line(&cfg, &ascii_input, &BTreeMap::new());
        let ascii_plain = strip_ansi(&ascii_line);
        assert_eq!(ascii_plain.width(), 50);
        assert_no_pua_chrome(&ascii_plain);

        assert_snapshot!(
            formatdoc! {"
                unicode: |{unicode_plain}|
                nerd:    |{nerd_plain}|
                ascii:   |{ascii_plain}|"
            },
            @"
        unicode: | Test Model > Ctx: 21% >               < expanded |
        nerd:    | Test Model \u{e0b0} Ctx: 21% \u{e0b0}               \u{e0b2} expanded |
        ascii:   | Test Model > Ctx: 21% >                          |
        "
        );
    }
}
