//! Pill-style statusline renderer.

use super::{
    FitBudget, ParsedStatus, RenderContext, RightAlignOpts, SegmentSlot, append_right_aligned,
    context_tier_style, fit_status_segments, format_tokens_k, has_explicit_color,
    parse_command_output, render_label_spans, resolved_segment_override,
};
use crate::color::{Color, Modifiers, Style, StyledSpan, contrast_fg_for};
use crate::config::{ContextThresholds, StatusLineConfig, StatusSegment, StatusSegmentRef};
use crate::protocol::ResolvedTheme;

struct PillPayload {
    pill_bg: Option<Color>,
    body_style: Style,
    ansi_spans: Vec<StyledSpan>,
    modifier_override: Option<Style>,
}

const fn track_style(theme: &ResolvedTheme) -> Style {
    let mut style = theme.status_bar;
    style.bg = None;
    style
}

pub(super) fn render_pill_bar(
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Vec<StyledSpan> {
    let bar_style = track_style(theme);
    let mut left_slots = collect_pill_slots(&config.left, config.context_thresholds, ctx, theme);
    let mut right_slots = collect_pill_slots(&config.right, config.context_thresholds, ctx, theme);
    fit_status_segments(
        &mut left_slots,
        &mut right_slots,
        FitBudget {
            available: usize::from(ctx.width),
            sep_width: 1,
            min_gap: 1,
            ascii: ctx.ascii,
        },
    );

    let mut spans = build_pill_spans(&left_slots, ctx, theme);
    let right_spans = build_pill_spans(&right_slots, ctx, theme);
    if spans.is_empty() && right_spans.is_empty() {
        return Vec::new();
    }

    let min_gap = usize::from(!spans.is_empty());
    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap,
            gap_style: Some(bar_style),
        },
    );

    spans
}

fn collect_pill_slots(
    segments: &[StatusSegment],
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Vec<SegmentSlot<PillPayload>> {
    segments
        .iter()
        .filter_map(|segment| {
            let (label, payload) = render_pill_segment(segment, thresholds, ctx, theme)?;
            let overhead = if ctx.ascii || payload.pill_bg.is_some() {
                2
            } else {
                0
            };
            Some(SegmentSlot {
                label,
                overhead,
                priority: segment.effective_priority(),
                payload,
            })
        })
        .collect()
}

fn build_pill_spans(
    slots: &[SegmentSlot<PillPayload>],
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Vec<StyledSpan> {
    let bar_style = track_style(theme);
    let mut out = Vec::new();

    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            out.push(StyledSpan::styled(" ", bar_style));
        }
        let payload = &slot.payload;
        let body_spans = render_label_spans(
            &slot.label,
            &payload.ansi_spans,
            payload.body_style,
            payload.modifier_override,
        );
        if ctx.ascii {
            let cap_style = bar_style.patch(theme.muted);
            out.push(StyledSpan::styled("[", cap_style));
            out.extend(body_spans);
            out.push(StyledSpan::styled("]", cap_style));
        } else if let Some(bg) = payload.pill_bg {
            if ctx.nerd {
                let cap_style = bar_style.fg(bg);
                out.push(StyledSpan::styled("\u{e0b6}", cap_style));
                out.extend(body_spans);
                out.push(StyledSpan::styled("\u{e0b4}", cap_style));
            } else {
                let pad_style = Style::default().bg(bg);
                out.push(StyledSpan::styled(" ", pad_style));
                out.extend(body_spans);
                out.push(StyledSpan::styled(" ", pad_style));
            }
        } else {
            out.extend(body_spans);
        }
    }

    out
}

fn render_pill_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, PillPayload)> {
    let override_style = resolved_segment_override(segment, theme);
    let (label, default_bg, default_style, ansi_spans) = match segment.kind_ref() {
        StatusSegmentRef::Model => {
            let (label, bg, style) = render_pill_model(ctx, theme);
            (label, bg, style, Vec::new())
        }
        StatusSegmentRef::Context => {
            let (label, bg, style) = render_pill_context(thresholds, ctx, theme);
            (label, bg, style, Vec::new())
        }
        StatusSegmentRef::Expanded => {
            let (label, bg, style) = render_pill_expanded(ctx, theme)?;
            (label, bg, style, Vec::new())
        }
        StatusSegmentRef::Status => {
            let (label, bg, style) = render_pill_status(ctx, theme)?;
            (label, bg, style, Vec::new())
        }
        StatusSegmentRef::Command(cmd) => render_pill_command(cmd, ctx, theme, override_style)?,
    };
    let (pill_bg, body_style) = apply_pill_override(default_bg, default_style, override_style);
    let modifier_override = (!ansi_spans.is_empty()).then_some(override_style).flatten();
    Some((
        label,
        PillPayload {
            pill_bg,
            body_style,
            ansi_spans,
            modifier_override,
        },
    ))
}

fn apply_pill_override(
    default_bg: Option<Color>,
    default_style: Style,
    override_style: Option<Style>,
) -> (Option<Color>, Style) {
    let Some(ov) = override_style else {
        return (default_bg, default_style);
    };
    let pill_bg = ov.bg.or(default_bg);
    let mut style = default_style;
    if let Some(bg) = ov.bg {
        style = style.bg(bg);
        if ov.fg.is_none() {
            style = style.fg(contrast_fg_for(bg, None));
        }
    }
    if let Some(fg) = ov.fg {
        style = style.fg(fg);
    }
    style.add_modifier.remove(ov.sub_modifier);
    style.add_modifier.insert(ov.add_modifier);
    style.sub_modifier.remove(ov.add_modifier);
    style.sub_modifier.insert(ov.sub_modifier);
    (pill_bg, style)
}

fn pill_body_style(
    bg: Option<Color>,
    fg: Option<Color>,
    bold: bool,
    fallback: Style,
) -> (Option<Color>, Style) {
    let Some(bg) = bg else {
        let style = if bold {
            fallback.add_modifier(Modifiers::BOLD)
        } else {
            fallback
        };
        return (None, style);
    };
    let mut style = Style::default().bg(bg).fg(contrast_fg_for(bg, fg));
    if bold {
        style = style.add_modifier(Modifiers::BOLD);
    }
    (Some(bg), style)
}

fn render_pill_model(
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> (String, Option<Color>, Style) {
    let label = ctx.model_display.to_owned();
    let (bg, style) = pill_body_style(
        theme.selected.bg,
        theme.selected.fg,
        true,
        track_style(theme),
    );
    (label, bg, style)
}

fn render_pill_expanded(
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, Option<Color>, Style)> {
    let bar_style = track_style(theme);
    ctx.expanded.then(|| {
        let (bg, style) = pill_body_style(theme.border.fg, bar_style.fg, false, bar_style);
        ("expanded".to_owned(), bg, style)
    })
}

fn render_pill_command(
    cmd: &[String],
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
    override_style: Option<Style>,
) -> Option<(String, Option<Color>, Style, Vec<StyledSpan>)> {
    let bar_style = track_style(theme);
    let output = ctx.command_outputs.get(cmd)?;
    let (plain, raw_spans) = parse_command_output(output)?;
    let (bg, style) = pill_body_style(theme.border.fg, bar_style.fg, false, bar_style);
    let ansi_spans = if has_explicit_color(override_style) {
        Vec::new()
    } else {
        raw_spans
    };
    Some((plain, bg, style, ansi_spans))
}

const fn context_usage_icon(pct: u64, nerd: bool) -> &'static str {
    if nerd {
        match pct {
            0..6 => "\u{f0130}",
            6..19 => "\u{f0a9e}",
            19..31 => "\u{f0a9f}",
            31..44 => "\u{f0aa0}",
            44..56 => "\u{f0aa1}",
            56..69 => "\u{f0aa2}",
            69..81 => "\u{f0aa3}",
            81..94 => "\u{f0aa4}",
            94.. => "\u{f0aa5}",
        }
    } else {
        match pct {
            0..12 => "○",
            12..37 => "◔",
            37..62 => "◑",
            62..87 => "◕",
            87.. => "●",
        }
    }
}

fn render_pill_context(
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> (String, Option<Color>, Style) {
    let bar_style = track_style(theme);
    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let seg_style = context_tier_style(pct, thresholds, theme);
        let label = if ctx.ascii {
            format!("{pct}%")
        } else {
            let icon = context_usage_icon(pct, ctx.nerd);
            format!("{icon} {pct}%")
        };
        let (bg, style) = pill_body_style(seg_style.fg, theme.selected.fg, false, seg_style);
        (label, bg, style)
    } else {
        let used = format_tokens_k(ctx.used_tokens);
        let label = if ctx.ascii {
            used
        } else {
            format!("◐ {used}")
        };
        let (bg, style) = pill_body_style(theme.border.fg, bar_style.fg, false, bar_style);
        (label, bg, style)
    }
}

fn render_pill_status(
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, Option<Color>, Style)> {
    let (label, seg_style) = match ctx.status {
        ParsedStatus::Idle => return None,
        ParsedStatus::Thinking => (
            if ctx.ascii {
                "thinking".to_owned()
            } else {
                "◌ thinking".to_owned()
            },
            theme.tool_running,
        ),
        ParsedStatus::Streaming => (
            if ctx.ascii {
                "streaming".to_owned()
            } else {
                "▸ streaming".to_owned()
            },
            theme.tool_ok,
        ),
        ParsedStatus::RunningTool(name) => (
            if ctx.ascii {
                name.to_owned()
            } else {
                format!("› {name}")
            },
            theme.tool_running,
        ),
    };
    let (bg, style) = pill_body_style(seg_style.fg, theme.selected.fg, false, seg_style);
    Some((label, bg, style))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::render_statusline_line;
    use super::super::tests::{assert_no_pua_chrome, sample_input, strip_ansi};
    use crate::color::parse_ansi_spans;
    use crate::config::StatusLineConfig;

    #[test]
    fn pill_mode_snapshots_unicode_nerd_and_ascii() {
        let cfg = StatusLineConfig::default();
        let outputs = BTreeMap::new();

        let unicode_line = render_statusline_line(&cfg, &sample_input(), &outputs);
        let unicode_plain = strip_ansi(&unicode_line);
        assert_eq!(unicode_plain.width(), 50);
        assert_no_pua_chrome(&unicode_plain);
        assert_snapshot!(
            unicode_plain,
            @" Sonnet 5.5   ◔ 21%                      expanded "
        );
        let unicode_spans = parse_ansi_spans(&unicode_line);
        assert_eq!(unicode_spans[0].text, " ");
        assert!(unicode_spans[0].style.bg.is_some());
        assert_eq!(unicode_spans[0].style.bg, unicode_spans[1].style.bg);

        let mut nerd_input = sample_input();
        nerd_input.glyphs.nerd = true;
        let nerd_line = render_statusline_line(&cfg, &nerd_input, &outputs);
        let nerd_plain = strip_ansi(&nerd_line);
        assert_eq!(nerd_plain.width(), 50);
        assert_snapshot!(
            nerd_plain,
            @"\u{e0b6}Sonnet 5.5\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}                    \u{e0b6}expanded\u{e0b4}"
        );
        let nerd_spans = parse_ansi_spans(&nerd_line);
        assert_eq!(nerd_spans[0].text, "\u{e0b6}");
        assert_eq!(nerd_spans[0].style.bg, None);

        let mut ascii_input = sample_input();
        ascii_input.glyphs.ascii = true;
        let ascii_line = render_statusline_line(&cfg, &ascii_input, &outputs);
        let ascii_plain = strip_ansi(&ascii_line);
        assert_eq!(ascii_plain.width(), 50);
        assert_no_pua_chrome(&ascii_plain);
        assert_snapshot!(
            ascii_plain,
            @"[Sonnet 5.5] [21%]                      [expanded]"
        );
    }
}
