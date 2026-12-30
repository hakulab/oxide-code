//! Pill-style statusline renderer.

use unicode_width::UnicodeWidthStr as _;

use super::{
    BarLayout, CollectedSlot, ContextUsage, ParsedStatus, RenderContext, RenderedBar, SegmentSlot,
    format_cost_label, format_dir_label, format_git_parts, format_mode_label, format_view_hint,
    has_explicit_color, mode_accent_style, render_bar, render_label_spans, resolve_command_segment,
    resolve_context_usage, resolved_segment_override, transparent_bar_style,
};
use crate::color::{Color, Effects, Style, StyledSpan, contrast_fg_for};
use crate::config::{
    ContextThresholds, ExpandedConfig, StatusLineConfig, StatusLineRow, StatusSegment,
    StatusSegmentKind,
};
use crate::protocol::{HitRegionAction, ResolvedTheme, SessionMode, TranscriptViewMode};

struct PillSecondaryPart {
    label: String,
    pill_bg: Option<Color>,
    body_style: Style,
    action: Option<HitRegionAction>,
}

struct PillPayload {
    pill_bg: Option<Color>,
    body_style: Style,
    ansi_spans: Vec<StyledSpan>,
    override_style: Option<Style>,
    secondary: Option<PillSecondaryPart>,
    is_plain: bool,
}

pub(super) fn render_pill_bar(
    config: &StatusLineConfig,
    row: &StatusLineRow,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let layout = BarLayout {
        available: usize::from(ctx.width),
        sep_width: 1,
        min_gap: 1,
        leading_pad: false,
        trailing_pad: 0,
        gap_style: transparent_bar_style(theme),
        pad_fill: None,
    };
    render_bar(
        row,
        ctx,
        layout,
        |segment| collect_pill_slot(segment, config, ctx, theme),
        |slot| {
            if slot.payload.secondary.take().is_some() {
                slot.overhead = single_pill_overhead(ctx.ascii, slot.payload.pill_bg.is_some());
                true
            } else {
                false
            }
        },
        |slots, _side| build_pill_side(slots, ctx, theme),
    )
}

fn collect_pill_slot(
    segment: &StatusSegment,
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<CollectedSlot<PillPayload>> {
    let (label, compact_label, payload) = render_pill_segment(segment, config, ctx, theme)?;
    let overhead = pill_slot_overhead(ctx.ascii, &payload);
    Some(CollectedSlot {
        label,
        compact_label,
        overhead,
        payload,
    })
}

fn pill_slot_overhead(ascii: bool, payload: &PillPayload) -> usize {
    if payload.is_plain {
        return 0;
    }
    let Some(secondary) = &payload.secondary else {
        return single_pill_overhead(ascii, payload.pill_bg.is_some());
    };
    let extra = if ascii {
        3
    } else if payload.pill_bg.is_some() && secondary.pill_bg.is_some() {
        4
    } else {
        1
    };
    extra + secondary.label.width()
}

const fn single_pill_overhead(ascii: bool, has_bg: bool) -> usize {
    if ascii || has_bg { 2 } else { 0 }
}

fn render_pill_segment(
    segment: &StatusSegment,
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, Option<String>, PillPayload)> {
    let override_style = resolved_segment_override(segment, theme);
    let mut compact_label = None;
    let (label, default_bg, default_style, ansi_spans, is_plain) = match &segment.kind {
        StatusSegmentKind::Model => {
            let (bg, style) = pill_body_style(
                theme.selected.bg,
                theme.selected.fg,
                true,
                transparent_bar_style(theme),
            );
            (ctx.model_display.to_owned(), bg, style, Vec::new(), false)
        }
        StatusSegmentKind::Mode => {
            let mode = ctx.session_mode?;
            let label = format_mode_label(mode, ctx.ascii).to_owned();
            let (bg, style) = match mode_accent_style(mode, theme) {
                Some(accent) => accent_pill_style(accent, mode == SessionMode::Yolo, theme),
                None => neutral_pill_style(theme),
            };
            (label, bg, style, Vec::new(), false)
        }
        StatusSegmentKind::Dir => {
            let label = format_dir_label(ctx, config.dir)?;
            let (bg, style) = neutral_pill_style(theme);
            (label, bg, style, Vec::new(), false)
        }
        StatusSegmentKind::Git => {
            let formatted = format_git_parts(ctx.env.git_info?, config.git, ctx)?;
            let label = formatted.label();
            let (bg, style) = neutral_pill_style(theme);
            let spans = if has_explicit_color(override_style) {
                Vec::new()
            } else {
                formatted.into_styled_spans(theme, bg)
            };
            (label, bg, style, spans, false)
        }
        StatusSegmentKind::Context => {
            let (label, bg, style) = render_pill_context(config.context_thresholds, ctx, theme);
            (label, bg, style, Vec::new(), false)
        }
        StatusSegmentKind::Cost => {
            let (label, compact) = format_cost_label(config.cost, ctx)?;
            compact_label = compact;
            let (bg, style) = neutral_pill_style(theme);
            (label, bg, style, Vec::new(), false)
        }
        StatusSegmentKind::Expanded => {
            let (label, bg, style, is_plain) = render_pill_expanded(config.expanded, ctx, theme)?;
            (label, bg, style, Vec::new(), is_plain)
        }
        StatusSegmentKind::Status => {
            let (label, bg, style) = render_pill_status(ctx, theme)?;
            (label, bg, style, Vec::new(), false)
        }
        StatusSegmentKind::Command(cmd) => {
            let (plain, ansi_spans) = resolve_command_segment(cmd, ctx, override_style)?;
            let (bg, style) = neutral_pill_style(theme);
            (plain, bg, style, ansi_spans, false)
        }
    };

    let (pill_bg, body_style) = match override_style {
        Some(ov) if is_plain => (None, default_style.patch(ov)),
        Some(ov) => {
            let patched = match (ov.bg, ov.fg) {
                (Some(bg), None) => ov.fg(contrast_fg_for(bg, None)),
                _ => ov,
            };
            (ov.bg.or(default_bg), default_style.patch(patched))
        }
        None => (default_bg, default_style),
    };

    let secondary = render_pill_secondary(&segment.kind, ctx, theme);

    Some((
        label,
        compact_label,
        PillPayload {
            pill_bg,
            body_style,
            ansi_spans,
            override_style,
            secondary,
            is_plain,
        },
    ))
}

fn render_pill_context(
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> (String, Option<Color>, Style) {
    match resolve_context_usage(thresholds, ctx, theme) {
        ContextUsage::Percent { pct, tier_style } => {
            let label = if ctx.ascii {
                format!("{pct}%")
            } else {
                let icon = context_usage_icon(pct, ctx.nerd);
                format!("{icon} {pct}%")
            };
            let (bg, style) = accent_pill_style(tier_style, false, theme);
            (label, bg, style)
        }
        ContextUsage::Tokens(used) => {
            let label = if ctx.ascii {
                used
            } else {
                let pct = if ctx.used_tokens == 0 { 0 } else { 50 };
                let icon = context_usage_icon(pct, ctx.nerd);
                format!("{icon} {used}")
            };
            let (bg, style) = neutral_pill_style(theme);
            (label, bg, style)
        }
    }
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

fn render_pill_expanded(
    expanded_cfg: ExpandedConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, Option<Color>, Style, bool)> {
    match ctx.transcript_view {
        TranscriptViewMode::Normal => {
            let label = format_view_hint(expanded_cfg, ctx)?;
            let style = transparent_bar_style(theme).patch(theme.muted);
            Some((label, None, style, true))
        }
        TranscriptViewMode::Expanded => {
            let (bg, style) = neutral_pill_style(theme);
            Some(("EXPANDED".to_owned(), bg, style, false))
        }
        TranscriptViewMode::Focus => {
            let (bg, style) = accent_pill_style(theme.border_focused, false, theme);
            Some(("FOCUS".to_owned(), bg, style, false))
        }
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
    let (bg, style) = accent_pill_style(seg_style, false, theme);
    Some((label, bg, style))
}

fn render_pill_secondary(
    kind: &StatusSegmentKind,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<PillSecondaryPart> {
    match kind {
        StatusSegmentKind::Model => ctx.reasoning_effort.map(|effort| {
            let (sec_bg, sec_style) = neutral_pill_style(theme);
            PillSecondaryPart {
                label: effort.to_owned(),
                pill_bg: sec_bg,
                body_style: sec_style,
                action: Some(HitRegionAction::SlashCommand {
                    command: "/effort".to_owned(),
                }),
            }
        }),
        StatusSegmentKind::Mode
        | StatusSegmentKind::Dir
        | StatusSegmentKind::Git
        | StatusSegmentKind::Context
        | StatusSegmentKind::Cost
        | StatusSegmentKind::Expanded
        | StatusSegmentKind::Status
        | StatusSegmentKind::Command(_) => None,
    }
}

fn neutral_pill_style(theme: &ResolvedTheme) -> (Option<Color>, Style) {
    let bar_style = transparent_bar_style(theme);
    pill_body_style(theme.border.fg, bar_style.fg, false, bar_style)
}

fn accent_pill_style(accent: Style, bold: bool, theme: &ResolvedTheme) -> (Option<Color>, Style) {
    pill_body_style(accent.fg, theme.selected.fg, bold, accent)
}

fn pill_body_style(
    bg: Option<Color>,
    fg: Option<Color>,
    bold: bool,
    fallback: Style,
) -> (Option<Color>, Style) {
    let Some(bg) = bg else {
        let style = if bold {
            fallback.add_effect(Effects::BOLD)
        } else {
            fallback
        };
        return (None, style);
    };
    let mut style = Style::default().bg(bg).fg(contrast_fg_for(bg, fg));
    if bold {
        style = style.add_effect(Effects::BOLD);
    }
    (Some(bg), style)
}

fn build_pill_side(
    slots: &[SegmentSlot<PillPayload>],
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> RenderedBar {
    let bar_style = transparent_bar_style(theme);
    let mut bar = RenderedBar::default();

    for (idx, slot) in slots.iter().enumerate() {
        if idx > 0 {
            bar.push_span(StyledSpan::styled(" ", bar_style));
        }
        let payload = &slot.payload;
        let body_spans = render_label_spans(
            &slot.label,
            &payload.ansi_spans,
            payload.body_style,
            payload.override_style,
        );
        if let Some(secondary) = &payload.secondary {
            push_composite_pill(&mut bar, slot, body_spans, secondary, bar_style, ctx, theme);
        } else {
            push_single_pill(&mut bar, slot, body_spans, bar_style, ctx, theme);
        }
    }

    bar
}

fn push_composite_pill(
    bar: &mut RenderedBar,
    slot: &SegmentSlot<PillPayload>,
    body_spans: Vec<StyledSpan>,
    secondary: &PillSecondaryPart,
    bar_style: Style,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) {
    if ctx.ascii {
        let cap_style = bar_style.patch(theme.muted);
        bar.push_region(slot.action.as_ref(), |bar| {
            bar.push_span(StyledSpan::styled("[", cap_style));
            bar.extend_spans(body_spans);
        });
        bar.push_span(StyledSpan::styled("|", cap_style));
        bar.push_region(secondary.action.as_ref(), |bar| {
            bar.push_span(StyledSpan::styled(
                secondary.label.clone(),
                secondary.body_style,
            ));
            bar.push_span(StyledSpan::styled("]", cap_style));
        });
    } else if let (Some(primary_bg), Some(secondary_bg)) = (slot.payload.pill_bg, secondary.pill_bg)
    {
        let primary_pad = Style::default().bg(primary_bg);
        let secondary_pad = Style::default().bg(secondary_bg);
        let (left_cap, right_cap) = if ctx.nerd {
            (
                StyledSpan::styled("\u{e0b6}", bar_style.fg(primary_bg)),
                StyledSpan::styled("\u{e0b4}", bar_style.fg(secondary_bg)),
            )
        } else {
            (
                StyledSpan::styled(" ", primary_pad),
                StyledSpan::styled(" ", secondary_pad),
            )
        };
        bar.push_region(slot.action.as_ref(), |bar| {
            bar.push_span(left_cap);
            bar.extend_spans(body_spans);
            bar.push_span(StyledSpan::styled(" ", primary_pad));
        });
        bar.push_region(secondary.action.as_ref(), |bar| {
            bar.push_span(StyledSpan::styled(" ", secondary_pad));
            bar.push_span(StyledSpan::styled(
                secondary.label.clone(),
                secondary.body_style,
            ));
            bar.push_span(right_cap);
        });
    } else {
        bar.push_region(slot.action.as_ref(), |bar| {
            bar.extend_spans(body_spans);
        });
        bar.push_span(StyledSpan::styled(" ", bar_style));
        bar.push_region(secondary.action.as_ref(), |bar| {
            bar.push_span(StyledSpan::styled(
                secondary.label.clone(),
                secondary.body_style,
            ));
        });
    }
}

fn push_single_pill(
    bar: &mut RenderedBar,
    slot: &SegmentSlot<PillPayload>,
    body_spans: Vec<StyledSpan>,
    bar_style: Style,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) {
    bar.push_region(slot.action.as_ref(), |bar| {
        if slot.payload.is_plain {
            bar.extend_spans(body_spans);
        } else if ctx.ascii {
            let cap_style = bar_style.patch(theme.muted);
            bar.push_span(StyledSpan::styled("[", cap_style));
            bar.extend_spans(body_spans);
            bar.push_span(StyledSpan::styled("]", cap_style));
        } else if let Some(bg) = slot.payload.pill_bg {
            let (left_cap, right_cap) = if ctx.nerd {
                let cap_style = bar_style.fg(bg);
                (
                    StyledSpan::styled("\u{e0b6}", cap_style),
                    StyledSpan::styled("\u{e0b4}", cap_style),
                )
            } else {
                let pad_style = Style::default().bg(bg);
                (
                    StyledSpan::styled(" ", pad_style),
                    StyledSpan::styled(" ", pad_style),
                )
            };
            bar.push_span(left_cap);
            bar.extend_spans(body_spans);
            bar.push_span(right_cap);
        } else {
            bar.extend_spans(body_spans);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use indoc::formatdoc;
    use insta::assert_snapshot;
    use unicode_width::UnicodeWidthStr as _;

    use super::super::tests::{assert_no_pua_chrome, sample_input, slice_display_cols, strip_ansi};
    use super::super::{render_statusline_line, render_statusline_output};
    use crate::color::{Effects, parse_ansi_spans, rgb};
    use crate::config::{StatusLineConfig, StatusSegment};
    use crate::protocol::{HitRegionAction, ThemeStyle};

    #[test]
    fn pill_mode_snapshots_unicode_nerd_and_ascii() {
        let cfg = StatusLineConfig::default();
        let outputs = BTreeMap::new();

        let unicode_line = render_statusline_line(&cfg, &sample_input(), &outputs);
        let unicode_plain = strip_ansi(&unicode_line);
        assert_eq!(unicode_plain.width(), 50);
        assert_no_pua_chrome(&unicode_plain);
        let unicode_spans = parse_ansi_spans(&unicode_line);
        assert_eq!(unicode_spans[0].text, " ");
        assert!(unicode_spans[0].style.bg.is_some());
        assert_eq!(unicode_spans[0].style.bg, unicode_spans[1].style.bg);

        let mut nerd_input = sample_input();
        nerd_input.glyphs.nerd = true;
        let nerd_line = render_statusline_line(&cfg, &nerd_input, &outputs);
        let nerd_plain = strip_ansi(&nerd_line);
        assert_eq!(nerd_plain.width(), 50);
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
            formatdoc! {"
                unicode: |{unicode_plain}|
                nerd:    |{nerd_plain}|
                ascii:   |{ascii_plain}|"
            },
            @"
        unicode: | Test Model   ◔ 21%                      EXPANDED |
        nerd:    |\u{e0b6}Test Model\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}                    \u{e0b6}EXPANDED\u{e0b4}|
        ascii:   |[Test Model] [21%]                      [EXPANDED]|
        "
        );
    }

    #[test]
    fn pill_without_background_omits_caps_and_preserves_bold_fallback() {
        let mut input = sample_input();
        input.theme.selected = Some(ThemeStyle::default());
        input.theme.border = Some(ThemeStyle::default());
        input.theme.tool_ok = Some(ThemeStyle::default());
        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::model()],
            vec![StatusSegment::expanded()],
        );

        let line = render_statusline_line(&cfg, &input, &BTreeMap::new());
        let spans = parse_ansi_spans(&line);

        assert_eq!(spans[0].text, "Test Model");
        assert_eq!(spans[0].style.bg, None);
        assert!(spans[0].style.add_effects.contains(Effects::BOLD));

        let expanded_span = spans
            .iter()
            .find(|span| span.text.ends_with("EXPANDED"))
            .expect("expanded span");
        assert_eq!(expanded_span.style.bg, None);
        assert!(!expanded_span.style.add_effects.contains(Effects::BOLD));
    }

    #[test]
    fn pill_override_preserves_explicit_fg_when_bg_is_also_overridden() {
        let input = sample_input();
        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::model().with_style(ThemeStyle {
                bg: Some("#11111b".to_owned()),
                fg: Some("#a6e3a1".to_owned()),
                ..ThemeStyle::default()
            })],
            vec![],
        );

        let line = render_statusline_line(&cfg, &input, &BTreeMap::new());
        let spans = parse_ansi_spans(&line);
        let model_span = spans
            .iter()
            .find(|span| span.text == "Test Model")
            .expect("model span");

        assert_eq!(model_span.style.bg, Some(rgb(0x11, 0x11, 0x1b)));
        assert_eq!(model_span.style.fg, Some(rgb(0xa6, 0xe3, 0xa1)));
    }

    #[test]
    fn pill_context_without_window_formats_raw_tokens_in_unicode_nerd_and_ascii() {
        let cfg = StatusLineConfig::with_segments(vec![StatusSegment::context()], vec![]);
        let cases: &[(Option<u64>, u64, bool, bool, &str)] = &[
            (None, 0, false, false, " ○ 0k "),
            (None, 1_500, false, false, " ◑ 1.5k "),
            (Some(0), 12_000, false, false, " ◑ 12k "),
            (None, 0, true, false, "\u{e0b6}\u{f0130} 0k\u{e0b4}"),
            (None, 1_500, true, false, "\u{e0b6}\u{f0aa1} 1.5k\u{e0b4}"),
            (None, 12_500, false, true, "[12k]"),
        ];

        for &(window_size, used_tokens, nerd, ascii, expected) in cases {
            let mut input = sample_input();
            input.context.window_size = window_size;
            input.context.used_tokens = used_tokens;
            input.glyphs.nerd = nerd;
            input.glyphs.ascii = ascii;

            let plain = strip_ansi(&render_statusline_line(&cfg, &input, &BTreeMap::new()));
            assert_eq!(
                plain, expected,
                "window={window_size:?} tokens={used_tokens} nerd={nerd} ascii={ascii}"
            );
        }
    }

    #[test]
    fn pill_status_renders_all_states_in_unicode_and_ascii() {
        let cfg = StatusLineConfig::with_segments(vec![StatusSegment::status()], vec![]);
        let cases: &[(&str, bool, &str)] = &[
            ("idle", false, ""),
            ("idle", true, ""),
            ("thinking", false, " ◌ thinking "),
            ("thinking", true, "[thinking]"),
            ("streaming", false, " ▸ streaming "),
            ("streaming", true, "[streaming]"),
            ("tool:bash", false, " › bash "),
            ("tool:bash", true, "[bash]"),
        ];

        for &(status, ascii, expected) in cases {
            let mut input = sample_input();
            input.status = status.to_owned();
            input.glyphs.ascii = ascii;

            let line = render_statusline_line(&cfg, &input, &BTreeMap::new());
            let plain = strip_ansi(&line);
            assert_eq!(plain, expected, "status={status} ascii={ascii}");

            if !expected.is_empty() && !ascii {
                let theme = crate::protocol::resolve_theme(&input.theme);
                let expected_bg = if status == "streaming" {
                    theme.tool_ok.fg
                } else {
                    theme.tool_running.fg
                };
                let spans = parse_ansi_spans(&line);
                assert_eq!(
                    spans[1].style.bg, expected_bg,
                    "status={status} background color"
                );
            }
        }
    }

    #[test]
    fn composite_model_effort_pill_renders_across_modes_and_omits_blank_effort() {
        let cfg = StatusLineConfig::with_segments(vec![StatusSegment::model()], vec![]);
        let theme = crate::protocol::resolve_theme(&sample_input().theme);

        // Missing or blank reasoning_effort emits only the single /model pill.
        for effort in [None, Some("   ")] {
            let mut input = sample_input();
            input.reasoning_effort = effort.map(str::to_owned);
            let out = render_statusline_output(&cfg, &input, &BTreeMap::new());
            assert_eq!(strip_ansi(&out.lines[0]), " Test Model ");
            assert_eq!(out.regions.len(), 1);
            assert_eq!(
                out.regions[0].action,
                HitRegionAction::SlashCommand {
                    command: "/model".to_owned(),
                }
            );
        }

        // Composite rendering across unicode, nerd, ascii, and no-bg modes.
        let cases = [
            (
                "unicode",
                false,
                false,
                false,
                " Test Model  high ",
                " Test Model ",
                " high ",
            ),
            (
                "nerd",
                true,
                false,
                false,
                "\u{e0b6}Test Model  high\u{e0b4}",
                "\u{e0b6}Test Model ",
                " high\u{e0b4}",
            ),
            (
                "ascii",
                false,
                true,
                false,
                "[Test Model|high]",
                "[Test Model",
                "high]",
            ),
            (
                "no-bg",
                false,
                false,
                true,
                "Test Model high",
                "Test Model",
                "high",
            ),
        ];

        for (label, nerd, ascii, no_bg, expected_plain, expected_model, expected_effort) in cases {
            let mut input = sample_input();
            input.glyphs.nerd = nerd;
            input.glyphs.ascii = ascii;
            input.reasoning_effort = Some("high".to_owned());
            if no_bg {
                input.theme.selected = Some(ThemeStyle::default());
                input.theme.border = Some(ThemeStyle::default());
            }

            let out = render_statusline_output(&cfg, &input, &BTreeMap::new());
            let plain = strip_ansi(&out.lines[0]);
            assert_eq!(plain, expected_plain, "case `{label}`");
            if !nerd || ascii {
                assert_no_pua_chrome(&plain);
            }
            assert_eq!(out.regions.len(), 2, "case `{label}`");
            assert_eq!(
                out.regions[0].action,
                HitRegionAction::SlashCommand {
                    command: "/model".to_owned(),
                },
                "case `{label}`"
            );
            assert_eq!(
                slice_display_cols(&plain, out.regions[0].col, out.regions[0].width),
                expected_model,
                "case `{label}`"
            );
            assert_eq!(
                out.regions[1].action,
                HitRegionAction::SlashCommand {
                    command: "/effort".to_owned(),
                },
                "case `{label}`"
            );
            assert_eq!(
                slice_display_cols(&plain, out.regions[1].col, out.regions[1].width),
                expected_effort,
                "case `{label}`"
            );

            if matches!(label, "unicode" | "nerd") {
                assert_composite_pill_styles(&out.lines[0], label, &theme);
            }
        }
    }

    #[test]
    fn composite_model_effort_pill_drops_effort_before_truncating_model() {
        let cfg = StatusLineConfig::with_segments(vec![StatusSegment::model()], vec![]);

        let mut narrow = sample_input();
        narrow.reasoning_effort = Some("high".to_owned());
        narrow.width = 14;
        let out_narrow = render_statusline_output(&cfg, &narrow, &BTreeMap::new());
        assert_eq!(strip_ansi(&out_narrow.lines[0]), " Test Model ");
        assert_eq!(out_narrow.regions.len(), 1);
        assert_eq!(
            out_narrow.regions[0].action,
            HitRegionAction::SlashCommand {
                command: "/model".to_owned(),
            }
        );

        narrow.width = 8;
        let out_truncated = render_statusline_output(&cfg, &narrow, &BTreeMap::new());
        assert_eq!(strip_ansi(&out_truncated.lines[0]), " Test … ");
        assert_eq!(out_truncated.regions.len(), 1);
    }

    fn assert_composite_pill_styles(
        line: &str,
        label: &str,
        theme: &crate::protocol::ResolvedTheme,
    ) {
        let spans = parse_ansi_spans(line);
        let model_span = spans
            .iter()
            .find(|s| s.text.contains("Test Model"))
            .expect("model span");
        let effort_span = spans
            .iter()
            .find(|s| s.text.contains("high"))
            .expect("effort span");
        assert_eq!(model_span.style.bg, theme.selected.bg, "case `{label}`");
        assert_eq!(effort_span.style.bg, theme.border.fg, "case `{label}`");
        assert_ne!(model_span.style.bg, effort_span.style.bg, "case `{label}`");
        if label == "nerd" {
            assert_eq!(spans[0].text, "\u{e0b6}");
            assert_eq!(spans[0].style.fg, theme.selected.bg);
            let last = spans.last().expect("right cap span");
            assert_eq!(last.text, "\u{e0b4}");
            assert_eq!(last.style.fg, theme.border.fg);
        }
    }
}
