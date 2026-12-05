//! Pill-style statusline renderer.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use ox_core::config::{ContextThresholds, StatusLineConfig, StatusSegment};

use crate::app::AppStatus;
use crate::style::theme::Theme;

use super::{
    RightAlignOpts, StatusContext, append_right_aligned, context_tier_style, contrast_fg_for,
    format_tokens_k,
};

pub(super) fn track_style(theme: &Theme) -> Style {
    let mut style = theme.chrome.status_bar;
    style.bg = None;
    style
}

pub(super) fn render_pill_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let bar_style = track_style(theme);
    let left_spans = render_pill_group(&config.left, config.context_thresholds, ctx, theme);
    let right_spans = render_pill_group(&config.right, config.context_thresholds, ctx, theme);
    if left_spans.is_empty() && right_spans.is_empty() {
        return Line::default();
    }

    let mut spans = Vec::with_capacity(left_spans.len() + 1);
    spans.push(Span::styled(" ", bar_style));
    spans.extend(left_spans);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 1,
            min_gap: 1,
            gap_style: Some(bar_style),
        },
    );

    Line::from(spans)
}

fn render_pill_group(
    segments: &[StatusSegment],
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let bar_style = track_style(theme);
    let mut out = Vec::new();
    let mut first = true;

    for segment in segments {
        let Some((label, pill_bg, body_style)) =
            render_pill_segment(segment, thresholds, ctx, theme)
        else {
            continue;
        };
        if !first {
            out.push(Span::styled(" ", bar_style));
        }
        if ctx.ascii {
            let cap_style = bar_style.patch(theme.chrome.muted);
            out.push(Span::styled("[", cap_style));
            out.push(Span::styled(label, body_style));
            out.push(Span::styled("]", cap_style));
        } else if let Some(bg) = pill_bg {
            let cap_style = bar_style.fg(bg);
            out.push(Span::styled("\u{e0b6}", cap_style));
            out.push(Span::styled(label, body_style));
            out.push(Span::styled("\u{e0b4}", cap_style));
        } else {
            out.push(Span::styled(label, body_style));
        }
        first = false;
    }

    out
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

fn render_pill_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<Color>, Style)> {
    match segment {
        StatusSegment::Model => Some(render_pill_model(ctx, theme)),
        StatusSegment::Context => Some(render_pill_context(thresholds, ctx, theme)),
        StatusSegment::Expanded => render_pill_expanded(ctx, theme),
        StatusSegment::Status => render_pill_status(ctx, theme),
        StatusSegment::Command(cmd) => render_pill_command(cmd, ctx, theme),
    }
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
) -> Option<(String, Option<Color>, Style)> {
    let bar_style = track_style(theme);
    let output = ctx.command_outputs.get(cmd)?;
    let first_line = output.lines().next().unwrap_or_default().trim();
    if first_line.is_empty() {
        None
    } else {
        let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
        Some((first_line.to_owned(), bg, style))
    }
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
