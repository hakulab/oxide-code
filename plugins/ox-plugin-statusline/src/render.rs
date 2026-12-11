//! Standalone ANSI statusline rendering engine for [`StatusLineStyle`] layouts.

mod pill;
mod plain;
mod powerline;

use std::cmp::Reverse;
use std::collections::BTreeMap;

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::color::{
    Effects, Style, StyledSpan, parse_ansi_spans, render_ansi_line, resolve_theme_style,
};
use crate::commands::CommandCache;
use crate::config::{
    ContextThresholds, StatusLineConfig, StatusLineStyle, StatusSegment, StatusSegmentKind,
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
        let config = crate::protocol::parse_statusline_config(input)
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
    let theme = crate::protocol::resolve_theme(&input.theme);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy)]
struct BarLayout {
    available: usize,
    sep_width: usize,
    min_gap: usize,
    leading_pad: bool,
    trailing_pad: usize,
    gap_style: Style,
    pad_fill: Option<Style>,
}

struct SegmentSlot<T> {
    label: String,
    overhead: usize,
    priority: i32,
    payload: T,
}

struct RenderedSegment {
    style: Style,
    override_style: Option<Style>,
    ansi_spans: Vec<StyledSpan>,
}

enum ContextUsage {
    Percent { pct: u64, tier_style: Style },
    Tokens(String),
}

#[derive(Clone, Copy)]
struct FitBudget {
    available: usize,
    sep_width: usize,
    min_gap: usize,
    ascii: bool,
}

#[derive(Clone, Copy)]
struct RightAlignOpts {
    width: u16,
    trailing_pad: usize,
    min_gap: usize,
    gap_style: Option<Style>,
}

fn render_bar<T>(
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    layout: BarLayout,
    collect: impl Fn(&StatusSegment) -> Option<SegmentSlot<T>>,
    build: impl Fn(&[SegmentSlot<T>], Side) -> Vec<StyledSpan>,
) -> Vec<StyledSpan> {
    let mut left_slots: Vec<_> = config.left.iter().filter_map(&collect).collect();
    let mut right_slots: Vec<_> = config.right.iter().filter_map(&collect).collect();
    fit_status_segments(
        &mut left_slots,
        &mut right_slots,
        FitBudget {
            available: layout.available,
            sep_width: layout.sep_width,
            min_gap: layout.min_gap,
            ascii: ctx.ascii,
        },
    );

    let left_spans = build(&left_slots, Side::Left);
    let right_spans = build(&right_slots, Side::Right);
    if left_spans.is_empty() && right_spans.is_empty() {
        let mut empty = Vec::new();
        if let Some(fill) = layout.pad_fill {
            pad_to_width(&mut empty, ctx.width, fill);
        }
        return empty;
    }

    let min_gap = if left_spans.is_empty() {
        0
    } else {
        layout.min_gap
    };
    let mut spans = Vec::with_capacity(left_spans.len() + usize::from(layout.leading_pad));
    if layout.leading_pad {
        spans.push(StyledSpan::styled(" ", layout.gap_style));
    }
    spans.extend(left_spans);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: layout.trailing_pad,
            min_gap,
            gap_style: Some(layout.gap_style),
        },
    );
    if let Some(fill) = layout.pad_fill {
        pad_to_width(&mut spans, ctx.width, fill);
    }

    spans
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

fn group_width<T>(items: &[SegmentSlot<T>], sep_width: usize) -> usize {
    if items.is_empty() {
        return 0;
    }
    let content: usize = items.iter().map(|i| i.label.width() + i.overhead).sum();
    content + sep_width.saturating_mul(items.len() - 1)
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

fn render_text_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, RenderedSegment)> {
    let override_style = resolved_segment_override(segment, theme);
    let (label, default_style, ansi_spans) = match &segment.kind {
        StatusSegmentKind::Model => {
            let mut style = Style::default().add_effect(Effects::BOLD);
            if let Some(fg) = theme.border_focused.fg.or(theme.status_bar.fg) {
                style = style.fg(fg);
            }
            (ctx.model_display.to_owned(), style, Vec::new())
        }

        StatusSegmentKind::Context => match resolve_context_usage(thresholds, ctx, theme) {
            ContextUsage::Percent { pct, tier_style } => {
                (format!("Ctx: {pct}%"), tier_style, Vec::new())
            }
            ContextUsage::Tokens(used) => (format!("Ctx: {used}"), theme.status_bar, Vec::new()),
        },

        StatusSegmentKind::Expanded => {
            if !ctx.expanded {
                return None;
            }
            ("expanded".to_owned(), theme.muted, Vec::new())
        }

        StatusSegmentKind::Status => match ctx.status {
            ParsedStatus::Idle => return None,
            ParsedStatus::Thinking => ("thinking".to_owned(), theme.tool_running, Vec::new()),
            ParsedStatus::Streaming => ("streaming".to_owned(), theme.tool_ok, Vec::new()),
            ParsedStatus::RunningTool(name) => (name.to_owned(), theme.tool_running, Vec::new()),
        },

        StatusSegmentKind::Command(cmd) => {
            let (plain, ansi_spans) = resolve_command_segment(cmd, ctx, override_style)?;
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

fn resolve_context_usage(
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> ContextUsage {
    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let tier_style = context_tier_style(pct, thresholds, theme);
        ContextUsage::Percent { pct, tier_style }
    } else {
        ContextUsage::Tokens(format_tokens_k(ctx.used_tokens))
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

fn resolve_command_segment(
    cmd: &[String],
    ctx: &RenderContext<'_>,
    override_style: Option<Style>,
) -> Option<(String, Vec<StyledSpan>)> {
    let output = ctx.command_outputs.get(cmd)?;
    let (plain, raw_spans) = parse_command_output(output)?;
    let ansi_spans = if has_explicit_color(override_style) {
        Vec::new()
    } else {
        raw_spans
    };
    Some((plain, ansi_spans))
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

fn has_explicit_color(style: Option<Style>) -> bool {
    style.is_some_and(|s| s.fg.is_some() || s.bg.is_some())
}

fn resolved_segment_override(segment: &StatusSegment, theme: &ResolvedTheme) -> Option<Style> {
    let theme_override = match &segment.kind {
        StatusSegmentKind::Model => theme.model,
        StatusSegmentKind::Expanded => theme.expanded,
        StatusSegmentKind::Command(_) => theme.command,
        StatusSegmentKind::Context | StatusSegmentKind::Status => None,
    };
    let segment_override = segment
        .has_style_override()
        .then(|| resolve_theme_style(&segment.style));
    match (theme_override, segment_override) {
        (Some(theme_style), Some(seg_style)) => Some(theme_style.patch(seg_style)),
        (Some(theme_style), None) => Some(theme_style),
        (None, Some(seg_style)) => Some(seg_style),
        (None, None) => None,
    }
}

fn render_label_spans(
    label: &str,
    ansi_spans: &[StyledSpan],
    base_style: Style,
    override_style: Option<Style>,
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
                merge_ansi_style(base_style, span.style, override_style),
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
            merge_ansi_style(base_style, Style::default(), override_style),
        ));
    }
    out
}

const fn merge_ansi_style(
    base_style: Style,
    ansi_style: Style,
    override_style: Option<Style>,
) -> Style {
    let style = base_style.patch(ansi_style);
    match override_style {
        Some(ov) => style.patch(ov),
        None => style,
    }
}

#[cfg(test)]
mod tests;
