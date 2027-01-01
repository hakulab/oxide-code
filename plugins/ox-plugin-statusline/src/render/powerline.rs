//! Powerline-style statusline renderer.

use unicode_width::UnicodeWidthStr as _;

use super::{
    BarLayout, CollectedSlot, RenderContext, RenderedBar, RenderedSegment, SegmentSlot, Side,
    render_bar, render_label_spans, render_text_segment,
};
use crate::color::{Style, StyledSpan, contrast_fg_for};
use crate::config::{StatusLineConfig, StatusLineRow};
use crate::protocol::{HitRegionAction, ResolvedTheme};

struct PowerlinePiece<'a> {
    spans: Vec<StyledSpan>,
    pill: Style,
    action: Option<&'a HitRegionAction>,
    is_plain: bool,
}

pub(super) fn render_powerline_bar(
    config: &StatusLineConfig,
    row: &StatusLineRow,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let (left_chevrons, right_chevrons) = if !ctx.ascii && ctx.nerd {
        (("\u{e0b0}", "\u{e0b1}"), ("\u{e0b2}", "\u{e0b3}"))
    } else {
        ((">", ">"), ("<", "<"))
    };
    let layout = BarLayout {
        sep_width: 0,
        min_gap: 1,
        gap_style: theme.status_bar,
        pad_fill: Some(theme.status_bar),
    };
    render_bar(
        row,
        ctx,
        layout,
        |segment| {
            let (label, compact_label, payload) =
                render_text_segment(segment, config, ctx, theme, "Ctx: ")?;
            let base_overhead = if payload.is_plain { 1 } else { 3 };
            let secondary_overhead = payload
                .secondary
                .as_ref()
                .map_or(0, |sec| 3 + sec.label.width());
            Some(CollectedSlot {
                label,
                compact_label,
                overhead: base_overhead + secondary_overhead,
                payload,
            })
        },
        |slot| {
            if slot.payload.secondary.take().is_some() {
                slot.overhead = if slot.payload.is_plain { 1 } else { 3 };
                true
            } else {
                false
            }
        },
        |slots, side| {
            let (chevron, thin_chevron) = match side {
                Side::Left => left_chevrons,
                Side::Right => right_chevrons,
            };
            build_powerline_side(slots, side, chevron, thin_chevron, theme)
        },
    )
}

fn build_powerline_side(
    slots: &[SegmentSlot<RenderedSegment>],
    side: Side,
    chevron: &'static str,
    thin_chevron: &'static str,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let mut pieces = Vec::with_capacity(slots.len() + 1);
    for slot in slots {
        if slot.payload.is_plain {
            let plain_style = theme.status_bar.patch(slot.payload.style);
            pieces.push(PowerlinePiece {
                spans: render_label_spans(
                    &slot.label,
                    &slot.payload.ansi_spans,
                    plain_style,
                    slot.payload.override_style,
                ),
                pill: theme.status_bar,
                action: slot.action.as_ref(),
                is_plain: true,
            });
            continue;
        }
        let pill = slot_pill_style(slot, theme);
        pieces.push(PowerlinePiece {
            spans: build_powerline_content(slot, pill, theme),
            pill,
            action: slot.action.as_ref(),
            is_plain: false,
        });
        if let Some(secondary) = &slot.payload.secondary {
            let sec_pill = neutral_powerline_pill(theme);
            let mut sec_style = sec_pill;
            if let Some(bg) = sec_pill.bg {
                sec_style = sec_style.fg(contrast_fg_for(bg, theme.status_bar.fg));
            }
            pieces.push(PowerlinePiece {
                spans: vec![StyledSpan::styled(secondary.label.clone(), sec_style)],
                pill: sec_pill,
                action: secondary.action.as_ref(),
                is_plain: false,
            });
        }
    }

    let mut bar = RenderedBar::default();
    for (idx, piece) in pieces.iter().enumerate() {
        if piece.is_plain {
            let content_spans = piece.spans.clone();
            bar.push_region(piece.action, |bar| match side {
                Side::Left => {
                    bar.push_span(StyledSpan::styled(" ", theme.status_bar));
                    bar.extend_spans(content_spans);
                }
                Side::Right => {
                    bar.extend_spans(content_spans);
                    bar.push_span(StyledSpan::styled(" ", theme.status_bar));
                }
            });
            continue;
        }
        let pill = piece.pill;
        let neighbor = match side {
            Side::Left => pieces.get(idx + 1).map(|next| next.pill),
            Side::Right => idx.checked_sub(1).map(|prev| pieces[prev].pill),
        }
        .unwrap_or(theme.status_bar);
        let cap = if pill.bg == neighbor.bg {
            let style = match pill.bg {
                Some(bg) => Style::new().bg(bg).fg(contrast_fg_for(bg, theme.muted.fg)),
                None => theme.muted,
            };
            StyledSpan::styled(thin_chevron, style)
        } else {
            StyledSpan::styled(chevron, chevron_style(pill, neighbor))
        };
        let content_spans = piece.spans.clone();
        let push_segment = |bar: &mut RenderedBar| {
            bar.push_region(piece.action, |bar| {
                bar.push_span(StyledSpan::styled(" ", pill));
                bar.extend_spans(content_spans);
                bar.push_span(StyledSpan::styled(" ", pill));
            });
        };

        match side {
            Side::Left => {
                push_segment(&mut bar);
                bar.push_span(cap);
            }
            Side::Right => {
                bar.push_span(cap);
                push_segment(&mut bar);
            }
        }
    }
    bar
}

fn slot_pill_style(slot: &SegmentSlot<RenderedSegment>, theme: &ResolvedTheme) -> Style {
    let mut pill = theme.status_bar;
    if slot.payload.is_plain {
        return pill;
    }
    if let Some(bg) = slot
        .payload
        .override_style
        .and_then(|s| s.bg)
        .or_else(|| slot.payload.semantic_bg())
        .or(theme.border.fg)
    {
        pill = pill.bg(bg);
    }
    pill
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
    let custom_background =
        payload.override_style.is_some_and(|s| s.bg.is_some()) || payload.semantic_bg().is_some();
    if !explicit_foreground && let Some(bg) = pill_style.bg {
        let preferred = if custom_background {
            theme.selected.fg
        } else {
            theme.status_bar.fg
        };
        style = style.fg(contrast_fg_for(bg, preferred));
    }
    style
}

fn neutral_powerline_pill(theme: &ResolvedTheme) -> Style {
    let mut pill = theme.status_bar;
    if let Some(bg) = theme.border.fg {
        pill = pill.bg(bg);
    }
    pill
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use indoc::formatdoc;
    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::render_statusline_line;
    use super::super::tests::{assert_no_pua_chrome, sample_input, strip_ansi};
    use crate::color::{contrast_fg_for, parse_ansi_spans};
    use crate::config::{StatusLineConfig, StatusLineStyle, StatusSegment};
    use crate::protocol::resolve_theme;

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
        unicode: | Test Model > ◔ 21% >                  < EXPANDED |
        nerd:    | Test Model \u{e0b0} \u{f0a9f} 21% \u{e0b0}                  \u{e0b2} EXPANDED |
        ascii:   | Test Model > Ctx: 21% >                          |
        "
        );
    }

    #[test]
    fn powerline_same_bg_neighbors_use_thin_chevrons_with_contrasting_fg() {
        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::dir(), StatusSegment::cost()],
            vec![StatusSegment::cost(), StatusSegment::expanded()],
        )
        .with_style(StatusLineStyle::Powerline);
        let mut input = sample_input();
        input.cwd = "/tmp/oxide-code".to_owned();
        input.cost_usd = Some(0.42);
        input.width = 60;
        input.glyphs.nerd = true;

        let line = render_statusline_line(&cfg, &input, &BTreeMap::new());
        let spans = parse_ansi_spans(&line);
        let theme = resolve_theme(&input.theme);
        let neutral_bg = theme.border.fg.expect("default theme border.fg");
        let expected_fg = contrast_fg_for(neutral_bg, theme.muted.fg);

        let left_thin = spans
            .iter()
            .find(|s| s.text == "\u{e0b1}")
            .expect("left thin powerline chevron");
        assert_eq!(left_thin.style.bg, Some(neutral_bg));
        assert_eq!(left_thin.style.fg, Some(expected_fg));
        assert_ne!(left_thin.style.fg, Some(neutral_bg));

        let right_thin = spans
            .iter()
            .find(|s| s.text == "\u{e0b3}")
            .expect("right thin powerline chevron");
        assert_eq!(right_thin.style.bg, Some(neutral_bg));
        assert_eq!(right_thin.style.fg, Some(expected_fg));
        assert_ne!(right_thin.style.fg, Some(neutral_bg));
    }
}
