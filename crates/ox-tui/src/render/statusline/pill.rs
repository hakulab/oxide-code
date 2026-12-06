//! Pill-style statusline renderer.

use ox_core::config::{ContextThresholds, StatusLineConfig, StatusSegment, StatusSegmentRef};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::{
    FitBudget, RightAlignOpts, SegmentSlot, StatusContext, StatusHitSpan, append_right_aligned,
    context_tier_style, contrast_fg_for, fit_status_segments, format_tokens_k, has_explicit_color,
    parse_command_output, render_label_spans, resolved_segment_override, segment_can_truncate,
    segment_drop_priority, segment_interactive, shift_hit_spans,
};
use crate::app::AppStatus;
use crate::style::theme::Theme;

struct PillPayload {
    pill_bg: Option<Color>,
    body_style: Style,
    ansi_spans: Vec<Span<'static>>,
    modifier_override: Option<Style>,
}

pub(super) fn track_style(theme: &Theme) -> Style {
    let mut style = theme.chrome.status_bar;
    style.bg = None;
    style
}

pub(super) fn render_pill_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (Line<'static>, Vec<StatusHitSpan>) {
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

    let (mut spans, mut left_hits) = build_pill_spans(&left_slots, ctx, theme);
    let (right_spans, mut right_hits) = build_pill_spans(&right_slots, ctx, theme);
    if spans.is_empty() && right_spans.is_empty() {
        return (Line::default(), Vec::new());
    }

    let min_gap = usize::from(!spans.is_empty());
    let right_start = append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap,
            gap_style: Some(bar_style),
        },
    );
    shift_hit_spans(&mut right_hits, right_start);
    left_hits.extend(right_hits);

    (Line::from(spans), left_hits)
}

fn collect_pill_slots(
    segments: &[StatusSegment],
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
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
                can_truncate: segment_can_truncate(segment),
                drop_priority: segment_drop_priority(segment),
                interactive: segment_interactive(segment),
                payload,
            })
        })
        .collect()
}

fn build_pill_spans(
    slots: &[SegmentSlot<PillPayload>],
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (Vec<Span<'static>>, Vec<StatusHitSpan>) {
    let bar_style = track_style(theme);
    let mut out = Vec::new();
    let mut hits = Vec::new();
    let mut col = 0usize;

    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            out.push(Span::styled(" ", bar_style));
            col += 1;
        }
        let start_col = col;
        let payload = &slot.payload;
        let label_w = slot.label.width();
        let body_spans = render_label_spans(
            &slot.label,
            &payload.ansi_spans,
            payload.body_style,
            payload.modifier_override,
        );
        if ctx.ascii {
            let cap_style = bar_style.patch(theme.chrome.muted);
            out.push(Span::styled("[", cap_style));
            out.extend(body_spans);
            out.push(Span::styled("]", cap_style));
            col += label_w + 2;
        } else if let Some(bg) = payload.pill_bg {
            let cap_style = bar_style.fg(bg);
            out.push(Span::styled("\u{e0b6}", cap_style));
            out.extend(body_spans);
            out.push(Span::styled("\u{e0b4}", cap_style));
            col += label_w + 2;
        } else {
            out.extend(body_spans);
            col += label_w;
        }
        if let Some(target) = slot.interactive {
            hits.push(StatusHitSpan {
                col: u16::try_from(start_col).unwrap_or(u16::MAX),
                width: u16::try_from(col.saturating_sub(start_col)).unwrap_or(u16::MAX),
                target,
            });
        }
    }

    (out, hits)
}

fn render_pill_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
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
            fallback.add_modifier(Modifier::BOLD)
        } else {
            fallback
        };
        return (None, style);
    };
    let mut style = Style::default().bg(bg).fg(contrast_fg_for(bg, fg));
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    (Some(bg), style)
}

fn render_pill_model(ctx: &StatusContext<'_>, theme: &Theme) -> (String, Option<Color>, Style) {
    let label = ctx.model_display.to_owned();
    let (bg, style) = pill_body_style(
        theme.overlay.selected.bg,
        theme.overlay.selected.fg,
        true,
        track_style(theme),
    );
    (label, bg, style)
}

fn render_pill_expanded(
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<Color>, Style)> {
    let bar_style = track_style(theme);
    ctx.expanded.then(|| {
        let label = if ctx.ascii {
            "expanded".to_owned()
        } else {
            "▾ expanded".to_owned()
        };
        let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
        (label, bg, style)
    })
}

fn render_pill_command(
    cmd: &[String],
    ctx: &StatusContext<'_>,
    theme: &Theme,
    override_style: Option<Style>,
) -> Option<(String, Option<Color>, Style, Vec<Span<'static>>)> {
    let bar_style = track_style(theme);
    let output = ctx.command_outputs.get(cmd)?;
    let (plain, raw_spans) = parse_command_output(output)?;
    let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
    let ansi_spans = if has_explicit_color(override_style) {
        Vec::new()
    } else {
        raw_spans
    };
    Some((plain, bg, style, ansi_spans))
}

fn context_usage_icon(pct: u64, nerd: bool) -> &'static str {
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
    ctx: &StatusContext<'_>,
    theme: &Theme,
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
        let (bg, style) =
            pill_body_style(seg_style.fg, theme.overlay.selected.fg, false, seg_style);
        (label, bg, style)
    } else {
        let used = format_tokens_k(ctx.used_tokens);
        let label = if ctx.ascii {
            used
        } else {
            format!("◐ {used}")
        };
        let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
        (label, bg, style)
    }
}

fn render_pill_status(
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<Color>, Style)> {
    let (label, seg_style) = match ctx.status {
        AppStatus::Idle => return None,
        AppStatus::Thinking => (
            if ctx.ascii {
                "thinking".to_owned()
            } else {
                "◌ thinking".to_owned()
            },
            theme.tool.running,
        ),
        AppStatus::Streaming => (
            if ctx.ascii {
                "streaming".to_owned()
            } else {
                "▸ streaming".to_owned()
            },
            theme.tool.ok,
        ),
        AppStatus::RunningTool(name) => (
            if ctx.ascii {
                name.clone()
            } else {
                format!("› {name}")
            },
            theme.tool.running,
        ),
    };
    let (bg, style) = pill_body_style(seg_style.fg, theme.overlay.selected.fg, false, seg_style);
    Some((label, bg, style))
}
