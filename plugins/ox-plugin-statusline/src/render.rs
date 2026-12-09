//! Standalone ANSI statusline rendering engine supporting `pill`, `plain`, and `powerline` modes.

mod pill;
mod plain;
mod powerline;

use std::cmp::Reverse;
use std::collections::BTreeMap;

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::color::{Style, StyledSpan, parse_ansi_spans, render_ansi_line, resolve_segment_style};
use crate::commands::CommandCache;
use crate::config::{
    ContextThresholds, StatusLineConfig, StatusLineStyle, StatusSegment, StatusSegmentRef,
};
use crate::protocol::{ResolvedTheme, StatusLineInput, StatusLineOutput};

/// Stateful statusline engine owning the shared [`CommandCache`].
#[derive(Debug, Clone, Default)]
pub struct StatuslineEngine {
    cache: CommandCache,
}

impl StatuslineEngine {
    /// Creates a new engine with default command cache settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new engine backed by `cache`.
    pub const fn with_cache(cache: CommandCache) -> Self {
        Self { cache }
    }

    /// Renders `input` into ANSI SGR lines, resolving any configured command segments via the
    /// shared TTL cache.
    pub async fn render(&self, input: &StatusLineInput) -> Result<StatusLineOutput, String> {
        let config = input
            .parse_config()
            .map_err(|err| format!("invalid statusline config: {err}"))?;

        let commands: Vec<&[String]> = config
            .left
            .iter()
            .chain(config.right.iter())
            .filter_map(StatusSegment::command)
            .collect();

        let command_outputs = self.cache.resolve_commands(&input.cwd, &commands).await;
        let line = render_statusline_line(&config, input, &command_outputs);

        Ok(StatusLineOutput { lines: vec![line] })
    }
}

/// Renders a single ANSI SGR statusline string from already-resolved command outputs.
pub fn render_statusline_line(
    config: &StatusLineConfig,
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
) -> String {
    let theme = input.theme.resolve();
    let status = ParsedStatus::parse(&input.status);
    let ctx = RenderContext {
        model_display: input.model_display(),
        used_tokens: input.context.used_tokens,
        context_window: input.context.window_size,
        status,
        expanded: input.expanded,
        width: input.width,
        separator: input.glyphs.status_separator.as_str(),
        ascii: input.glyphs.ascii,
        nerd: input.glyphs.nerd,
        command_outputs,
    };

    let spans = match config.style {
        StatusLineStyle::Pill => pill::render_pill_bar(config, &ctx, &theme),
        StatusLineStyle::Plain => plain::render_plain_bar(config, &ctx, &theme),
        StatusLineStyle::Powerline => powerline::render_powerline_bar(config, &ctx, &theme),
    };

    render_ansi_line(&spans)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedStatus<'a> {
    Idle,
    Thinking,
    Streaming,
    RunningTool(&'a str),
}

impl<'a> ParsedStatus<'a> {
    fn parse(raw: &'a str) -> Self {
        match raw.trim() {
            "" | "idle" => Self::Idle,
            "thinking" => Self::Thinking,
            "streaming" => Self::Streaming,
            other => Self::RunningTool(other.strip_prefix("tool:").unwrap_or(other)),
        }
    }
}

struct RenderContext<'a> {
    model_display: &'a str,
    used_tokens: u64,
    context_window: Option<u64>,
    status: ParsedStatus<'a>,
    expanded: bool,
    width: u16,
    separator: &'a str,
    ascii: bool,
    nerd: bool,
    command_outputs: &'a BTreeMap<Vec<String>, String>,
}

#[derive(Clone, Copy)]
struct RightAlignOpts {
    width: u16,
    trailing_pad: usize,
    min_gap: usize,
    gap_style: Option<Style>,
}

struct SegmentSlot<T> {
    label: String,
    overhead: usize,
    priority: i32,
    payload: T,
}

#[derive(Clone, Copy)]
struct FitBudget {
    available: usize,
    sep_width: usize,
    min_gap: usize,
    ascii: bool,
}

fn resolved_segment_override(segment: &StatusSegment, theme: &ResolvedTheme) -> Option<Style> {
    let theme_override = match segment.kind_ref() {
        StatusSegmentRef::Model => theme.model,
        StatusSegmentRef::Expanded => theme.expanded,
        StatusSegmentRef::Command(_) => theme.command,
        StatusSegmentRef::Context | StatusSegmentRef::Status => None,
    };
    let segment_override = segment.style().map(resolve_segment_style);
    match (theme_override, segment_override) {
        (Some(theme_style), Some(seg_style)) => Some(theme_style.patch(seg_style)),
        (Some(theme_style), None) => Some(theme_style),
        (None, Some(seg_style)) => Some(seg_style),
        (None, None) => None,
    }
}

fn has_explicit_color(style: Option<Style>) -> bool {
    style.is_some_and(|s| s.fg.is_some() || s.bg.is_some())
}

fn parse_command_output(output: &str) -> Option<(String, Vec<StyledSpan>)> {
    let first_line = output.lines().next().unwrap_or_default().trim();
    if first_line.is_empty() {
        return None;
    }
    let parsed = parse_ansi_spans(first_line);
    let plain: String = parsed.iter().map(|s| s.text.as_str()).collect();
    if plain.trim().is_empty() {
        return None;
    }
    let has_ansi_style = parsed.iter().any(|s| s.style != Style::default());
    let spans = if has_ansi_style { parsed } else { Vec::new() };
    Some((plain, spans))
}

fn render_label_spans(
    label: &str,
    ansi_spans: &[StyledSpan],
    base_style: Style,
    modifier_override: Option<Style>,
) -> Vec<StyledSpan> {
    if ansi_spans.is_empty() {
        return vec![StyledSpan::styled(label.to_owned(), base_style)];
    }
    let mut out = Vec::new();
    let mut label_chars = label.chars().peekable();
    let mut truncated = false;
    for span in ansi_spans {
        let mut chunk = String::new();
        for ch in span.text.chars() {
            if label_chars.peek() == Some(&ch) {
                chunk.push(ch);
                _ = label_chars.next();
            } else {
                truncated = true;
                break;
            }
        }
        if !chunk.is_empty() {
            out.push(StyledSpan::styled(
                chunk,
                merge_ansi_style(base_style, span.style, modifier_override),
            ));
        }
        if truncated || label_chars.peek().is_none() {
            break;
        }
    }
    let tail: String = label_chars.collect();
    if !tail.is_empty() {
        out.push(StyledSpan::styled(
            tail,
            merge_ansi_style(base_style, Style::default(), modifier_override),
        ));
    }
    out
}

const fn merge_ansi_style(
    base_style: Style,
    ansi_style: Style,
    modifier_override: Option<Style>,
) -> Style {
    let style = base_style.patch(ansi_style);
    match modifier_override {
        Some(ov) => style.patch(ov),
        None => style,
    }
}

fn group_width<T>(items: &[SegmentSlot<T>], sep_width: usize) -> usize {
    if items.is_empty() {
        return 0;
    }
    let content: usize = items.iter().map(|i| i.label.width() + i.overhead).sum();
    content + sep_width.saturating_mul(items.len() - 1)
}

fn combined_width<T>(
    left: &[SegmentSlot<T>],
    right: &[SegmentSlot<T>],
    budget: FitBudget,
) -> usize {
    let lw = group_width(left, budget.sep_width);
    let rw = group_width(right, budget.sep_width);
    if !left.is_empty() && !right.is_empty() {
        lw + budget.min_gap + rw
    } else {
        lw + rw
    }
}

fn fit_status_segments<T>(
    left: &mut Vec<SegmentSlot<T>>,
    right: &mut Vec<SegmentSlot<T>>,
    budget: FitBudget,
) {
    if budget.available == 0 {
        left.clear();
        right.clear();
        return;
    }

    while left.len() + right.len() > 1 && combined_width(left, right, budget) > budget.available {
        let drop_target = left
            .iter()
            .enumerate()
            .map(|(idx, slot)| (true, idx, slot.priority))
            .chain(
                right
                    .iter()
                    .enumerate()
                    .map(|(idx, slot)| (false, idx, slot.priority)),
            )
            .min_by_key(|&(is_left, idx, priority)| (priority, is_left, Reverse(idx)));

        match drop_target {
            Some((true, idx, _)) => {
                left.remove(idx);
            }
            Some((false, idx, _)) => {
                right.remove(idx);
            }
            None => break,
        }
    }

    let last = if left.is_empty() { right } else { left };
    if last.len() == 1 && group_width(last, budget.sep_width) > budget.available {
        if last[0].overhead >= budget.available {
            last.clear();
        } else {
            let max_label = budget.available - last[0].overhead;
            last[0].label = truncate_to_width(&last[0].label, max_label, budget.ascii);
        }
    }
}

fn truncate_to_width(text: &str, max_width: usize, ascii: bool) -> String {
    if text.width() <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }

    let ellipsis = if ascii {
        if max_width < 3 {
            return ".".repeat(max_width);
        }
        "..."
    } else {
        "…"
    };
    let ellipsis_width = ellipsis.width();
    let target = max_width.saturating_sub(ellipsis_width);
    if target == 0 {
        return ellipsis.to_owned();
    }

    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > target {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push_str(ellipsis);
    out
}

fn append_right_aligned(
    spans: &mut Vec<StyledSpan>,
    right_spans: Vec<StyledSpan>,
    opts: RightAlignOpts,
) {
    if right_spans.is_empty() {
        return;
    }
    let left_width: usize = spans.iter().map(StyledSpan::width).sum();
    let right_width: usize = right_spans.iter().map(StyledSpan::width).sum();
    let total = usize::from(opts.width);
    let pad = total
        .saturating_sub(left_width)
        .saturating_sub(right_width)
        .saturating_sub(opts.trailing_pad);
    let gap_len = pad.max(opts.min_gap);
    if gap_len > 0 {
        let gap = " ".repeat(gap_len);
        spans.push(match opts.gap_style {
            Some(style) => StyledSpan::styled(gap, style),
            None => StyledSpan::raw(gap),
        });
    }
    spans.extend(right_spans);
}

fn pad_to_width(spans: &mut Vec<StyledSpan>, width: u16, fill_style: Style) {
    let current: usize = spans.iter().map(StyledSpan::width).sum();
    let target = usize::from(width);
    if current < target {
        spans.push(StyledSpan::styled(" ".repeat(target - current), fill_style));
    }
}

const fn context_tier_style(
    pct: u64,
    thresholds: ContextThresholds,
    theme: &ResolvedTheme,
) -> Style {
    if pct >= thresholds.error_pct as u64 {
        theme.tool_error
    } else if pct >= thresholds.warn_pct as u64 {
        theme.tool_running
    } else {
        theme.tool_ok
    }
}

fn format_tokens_k(tokens: u64) -> String {
    if tokens == 0 {
        return "0k".to_owned();
    }
    if tokens.is_multiple_of(1000) {
        return format!("{}k", tokens / 1000);
    }
    let whole = tokens / 1000;
    let tenths = (tokens % 1000) / 100;
    if whole >= 10 || tenths == 0 {
        format!("{whole}k")
    } else {
        format!("{whole}.{tenths}k")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use insta::assert_snapshot;
    use serde_json::Value;
    use unicode_width::UnicodeWidthStr as _;

    use super::render_statusline_line;
    use crate::color::{Color, Modifiers, parse_ansi_spans};
    use crate::config::{SegmentStyle, StatusLineConfig, StatusLineStyle, StatusSegment};
    use crate::protocol::{
        ContextInput, GlyphsInput, ModelInput, StatusLineInput, ThemeInput, ThemeStyle,
    };

    fn sample_input() -> StatusLineInput {
        StatusLineInput {
            cwd: String::new(),
            model: ModelInput {
                id: "claude-sonnet-5-5".to_owned(),
                display_name: Some("Sonnet 5.5".to_owned()),
            },
            context: ContextInput {
                used_tokens: 42_000,
                window_size: Some(200_000),
            },
            status: "idle".to_owned(),
            width: 50,
            expanded: true,
            theme: ThemeInput::default(),
            glyphs: GlyphsInput::default(),
            config: Value::Null,
        }
    }

    fn strip_ansi(s: &str) -> String {
        parse_ansi_spans(s)
            .into_iter()
            .map(|span| span.text)
            .collect()
    }

    fn assert_no_pua_chrome(text: &str) {
        for glyph in ['\u{e0b0}', '\u{e0b2}', '\u{e0b4}', '\u{e0b6}'] {
            assert!(
                !text.contains(glyph),
                "unexpected Nerd Font PUA glyph U+{:04X} in {text:?}",
                u32::from(glyph)
            );
        }
    }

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
            @" Sonnet 5.5 · Ctx: 21% · bash            expanded "
        );

        let spans = parse_ansi_spans(&line);
        let status_bar_bg = Some(Color::Rgb(0x31, 0x32, 0x44));
        assert!(
            spans.iter().all(|s| s.style.bg == status_bar_bg),
            "every plain-mode span should carry status_bar.bg: {spans:?}"
        );
    }

    #[test]
    fn powerline_mode_snapshots_unicode_nerd_and_ascii_with_full_row_padding() {
        let cfg = StatusLineConfig::default().with_style(StatusLineStyle::Powerline);
        let input = sample_input();

        let unicode_line = render_statusline_line(&cfg, &input, &BTreeMap::new());
        let unicode_plain = strip_ansi(&unicode_line);
        assert_eq!(unicode_plain.width(), 50);
        assert_no_pua_chrome(&unicode_plain);
        assert_snapshot!(
            unicode_plain,
            @" Sonnet 5.5 > Ctx: 21% >               < expanded "
        );

        let mut nerd_input = sample_input();
        nerd_input.glyphs.nerd = true;
        let nerd_line = render_statusline_line(&cfg, &nerd_input, &BTreeMap::new());
        let nerd_plain = strip_ansi(&nerd_line);
        assert_eq!(nerd_plain.width(), 50);
        assert_snapshot!(
            nerd_plain,
            @" Sonnet 5.5 \u{e0b0} Ctx: 21% \u{e0b0}               \u{e0b2} expanded "
        );

        let mut ascii_input = sample_input();
        ascii_input.glyphs.ascii = true;
        ascii_input.expanded = false;
        let ascii_line = render_statusline_line(&cfg, &ascii_input, &BTreeMap::new());
        let ascii_plain = strip_ansi(&ascii_line);
        assert_eq!(ascii_plain.width(), 50);
        assert_no_pua_chrome(&ascii_plain);
        assert_snapshot!(
            ascii_plain,
            @" Sonnet 5.5 > Ctx: 21% >                          "
        );
    }

    #[test]
    fn three_layer_color_overrides_and_wcag_contrast_fg() {
        let mut input = sample_input();
        input.expanded = false;
        input.theme.model = Some(ThemeStyle {
            bg: Some("#11111b".to_owned()),
            italic: Some(true),
            ..ThemeStyle::default()
        });

        let cfg_layer2 = StatusLineConfig::with_segments(vec![StatusSegment::Model], vec![]);
        let line_layer2 = render_statusline_line(&cfg_layer2, &input, &BTreeMap::new());
        let spans_layer2 = parse_ansi_spans(&line_layer2);
        let model_span = spans_layer2
            .iter()
            .find(|s| s.text == "Sonnet 5.5")
            .expect("model span");
        assert_eq!(model_span.style.bg, Some(Color::Rgb(0x11, 0x11, 0x1b)));
        assert_eq!(model_span.style.fg, Some(Color::Rgb(0xef, 0xf1, 0xf5)));
        assert!(model_span.style.add_modifier.contains(Modifiers::ITALIC));

        let cfg_layer3 = StatusLineConfig::with_segments(
            vec![StatusSegment::Model.with_style(SegmentStyle {
                bg: Some("#f9e2af".to_owned()),
                bold: Some(false),
                ..SegmentStyle::default()
            })],
            vec![],
        );
        let line_layer3 = render_statusline_line(&cfg_layer3, &input, &BTreeMap::new());
        let spans_layer3 = parse_ansi_spans(&line_layer3);
        let model_span3 = spans_layer3
            .iter()
            .find(|s| s.text == "Sonnet 5.5")
            .expect("model span");
        assert_eq!(model_span3.style.bg, Some(Color::Rgb(0xf9, 0xe2, 0xaf)));
        assert_eq!(model_span3.style.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
        assert!(!model_span3.style.add_modifier.contains(Modifiers::BOLD));
        assert!(model_span3.style.add_modifier.contains(Modifiers::ITALIC));
    }

    #[test]
    fn narrow_width_hides_whole_segments_in_default_priority_order() {
        let cmd = vec!["git".to_owned(), "branch".to_owned()];
        let mut outputs = BTreeMap::new();
        outputs.insert(cmd.clone(), "main".to_owned());

        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::Model,
                StatusSegment::Status,
                StatusSegment::Context,
                StatusSegment::Command(cmd),
            ],
            vec![StatusSegment::Expanded],
        )
        .with_style(StatusLineStyle::Plain);

        let mut input = sample_input();
        input.model.display_name = Some("Sonnet 5.5".to_owned());
        input.status = "tool:bash".to_owned();

        let render_at = |width: u16| -> String {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert_eq!(plain.width(), usize::from(width));
            plain
        };

        // All 5 segments fit: " Sonnet 5.5 · bash · Ctx: 21% · main  expanded " = 47 cols.
        let full = render_at(47);
        assert!(full.contains("Sonnet 5.5"));
        assert!(full.contains("bash"));
        assert!(full.contains("Ctx: 21%"));
        assert!(full.contains("main"));
        assert!(full.contains("expanded"));

        // 1. Expanded (10) hides first.
        let no_expanded = render_at(46);
        assert!(!no_expanded.contains("expanded"));
        assert!(no_expanded.contains("main"));
        assert!(no_expanded.contains("Ctx: 21%"));
        assert!(no_expanded.contains("bash"));
        assert!(no_expanded.contains("Sonnet 5.5"));

        // 2. Command (40) hides next (" Sonnet 5.5 · bash · Ctx: 21% · main " = 37 cols).
        let no_command = render_at(36);
        assert!(!no_command.contains("main"));
        assert!(no_command.contains("Ctx: 21%"));
        assert!(no_command.contains("bash"));
        assert!(no_command.contains("Sonnet 5.5"));

        // 3. Context (50) hides next (" Sonnet 5.5 · bash · Ctx: 21% " = 30 cols).
        let no_context = render_at(29);
        assert!(!no_context.contains("Ctx: 21%"));
        assert!(no_context.contains("bash"));
        assert!(no_context.contains("Sonnet 5.5"));

        // 4. Status (60) hides next (" Sonnet 5.5 · bash " = 19 cols).
        let model_only = render_at(18);
        assert!(!model_only.contains("bash"));
        assert!(model_only.contains("Sonnet 5.5"));
        assert!(!model_only.contains('…'));

        // 5. Last remaining segment (Model, 100) truncates when it alone overflows (" Sonnet 5.5 " = 12 cols).
        let truncated = render_at(10);
        assert!(truncated.contains('…'));
        assert!(truncated.trim().starts_with("Sonnet"));
    }

    #[test]
    fn custom_priority_overrides_defaults_and_crosses_sides() {
        let cmd = vec!["git".to_owned(), "branch".to_owned()];
        let mut outputs = BTreeMap::new();
        outputs.insert(cmd.clone(), "feat".to_owned());

        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::Model, StatusSegment::Context],
            vec![
                StatusSegment::Command(cmd).with_priority(80),
                StatusSegment::Expanded.with_priority(120),
            ],
        )
        .with_style(StatusLineStyle::Plain);

        let mut input = sample_input();
        input.model.display_name = Some("Sonnet".to_owned());

        let render_at = |width: u16| -> String {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert_eq!(plain.width(), usize::from(width));
            plain
        };

        // Full: " Sonnet · Ctx: 21%  feat · expanded " = 36 cols.
        let full = render_at(36);
        assert!(full.contains("Sonnet"));
        assert!(full.contains("Ctx: 21%"));
        assert!(full.contains("feat"));
        assert!(full.contains("expanded"));

        // Context (50, left) hides before right-side Command (80) and Expanded (120).
        let no_context = render_at(35);
        assert!(!no_context.contains("Ctx: 21%"));
        assert!(no_context.contains("Sonnet"));
        assert!(no_context.contains("feat"));
        assert!(no_context.contains("expanded"));

        // Command (80, right) hides next (" Sonnet  feat · expanded " = 25 cols).
        let model_and_expanded = render_at(24);
        assert!(!model_and_expanded.contains("feat"));
        assert!(model_and_expanded.contains("Sonnet"));
        assert!(model_and_expanded.contains("expanded"));

        // Model (100, left) hides before Expanded (120, right) (" Sonnet  expanded " = 18 cols).
        let expanded_only = render_at(17);
        assert!(!expanded_only.contains("Sonnet"));
        assert!(expanded_only.contains("expanded"));
    }

    #[test]
    fn equal_priority_breaks_ties_right_before_left_then_rightmost_first() {
        let cmd_a = vec!["a".to_owned()];
        let cmd_b = vec!["b".to_owned()];
        let cmd_c = vec!["c".to_owned()];
        let cmd_d = vec!["d".to_owned()];
        let mut outputs = BTreeMap::new();
        outputs.insert(cmd_a.clone(), "AAAA".to_owned());
        outputs.insert(cmd_b.clone(), "BBBB".to_owned());
        outputs.insert(cmd_c.clone(), "CCCC".to_owned());
        outputs.insert(cmd_d.clone(), "DDDD".to_owned());

        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::Command(cmd_a).with_priority(50),
                StatusSegment::Command(cmd_b).with_priority(50),
            ],
            vec![
                StatusSegment::Command(cmd_c).with_priority(50),
                StatusSegment::Command(cmd_d).with_priority(50),
            ],
        )
        .with_style(StatusLineStyle::Plain);

        let input = sample_input();
        let render_at = |width: u16| -> String {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert_eq!(plain.width(), usize::from(width));
            plain
        };

        // Full: " AAAA · BBBB  CCCC · DDDD " = 26 cols.
        let full = render_at(26);
        assert!(full.contains("AAAA") && full.contains("BBBB"));
        assert!(full.contains("CCCC") && full.contains("DDDD"));

        // Rightmost on right (DDDD) hides first.
        let drop_d = render_at(25);
        assert!(drop_d.contains("AAAA") && drop_d.contains("BBBB") && drop_d.contains("CCCC"));
        assert!(!drop_d.contains("DDDD"));

        // Remaining on right (CCCC) hides second (" AAAA · BBBB  CCCC " = 19 cols).
        let drop_c = render_at(18);
        assert!(drop_c.contains("AAAA") && drop_c.contains("BBBB"));
        assert!(!drop_c.contains("CCCC"));

        // Rightmost on left (BBBB) hides third (" AAAA · BBBB " = 13 cols).
        let drop_b = render_at(12);
        assert!(drop_b.contains("AAAA"));
        assert!(!drop_b.contains("BBBB"));
    }

    #[test]
    fn tiny_widths_never_exceed_budget_across_styles() {
        let outputs = BTreeMap::new();
        for style in [
            StatusLineStyle::Plain,
            StatusLineStyle::Pill,
            StatusLineStyle::Powerline,
        ] {
            let cfg = StatusLineConfig::default().with_style(style);
            for (ascii, nerd) in [(false, false), (false, true), (true, false), (true, true)] {
                for width in [0_u16, 1, 2, 3, 4, 15, 25, 40] {
                    let mut input = sample_input();
                    input.width = width;
                    input.glyphs.ascii = ascii;
                    input.glyphs.nerd = nerd;
                    let plain = strip_ansi(&render_statusline_line(&cfg, &input, &outputs));
                    if ascii || !nerd {
                        assert_no_pua_chrome(&plain);
                    }
                    assert!(
                        plain.width() <= usize::from(width),
                        "style={style:?} ascii={ascii} nerd={nerd} width={width} produced {plain:?} (w={})",
                        plain.width()
                    );
                    if matches!(style, StatusLineStyle::Plain | StatusLineStyle::Powerline) {
                        assert_eq!(
                            plain.width(),
                            usize::from(width),
                            "style={style:?} ascii={ascii} nerd={nerd} width={width} should pad to full row: {plain:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ansi_command_segment_preserves_embedded_colors_unless_overridden() {
        let cmd = vec!["git".to_owned(), "status".to_owned()];
        let mut outputs = BTreeMap::new();
        outputs.insert(
            cmd.clone(),
            concat!("\x1b[32m", "main", "\x1b[0m \x1b[33m*1\x1b[0m").to_owned(),
        );

        let cfg =
            StatusLineConfig::with_segments(vec![StatusSegment::Command(cmd.clone())], vec![]);
        let line = render_statusline_line(&cfg, &sample_input(), &outputs);
        let spans = parse_ansi_spans(&line);
        let main_span = spans.iter().find(|s| s.text == "main").expect("main span");
        let dirty_span = spans.iter().find(|s| s.text == "*1").expect("dirty span");
        assert_eq!(main_span.style.fg, Some(Color::Green));
        assert_eq!(dirty_span.style.fg, Some(Color::Yellow));

        let cfg_override = StatusLineConfig::with_segments(
            vec![StatusSegment::Command(cmd).with_style(SegmentStyle {
                fg: Some("#ffffff".to_owned()),
                ..SegmentStyle::default()
            })],
            vec![],
        );
        let line_override = render_statusline_line(&cfg_override, &sample_input(), &outputs);
        let spans_override = parse_ansi_spans(&line_override);
        let combined = spans_override
            .iter()
            .find(|s| s.text == "main *1")
            .expect("overridden command span");
        assert_eq!(combined.style.fg, Some(Color::Rgb(0xff, 0xff, 0xff)));
    }
}
