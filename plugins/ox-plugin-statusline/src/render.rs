//! Standalone ANSI statusline rendering engine for [`StatusLineStyle`] layouts.

mod pill;
mod plain;
mod powerline;

use std::cmp::Reverse;
use std::collections::BTreeMap;

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::color::{
    Color, Effects, Style, StyledSpan, parse_ansi_spans, render_ansi_line, resolve_theme_style,
    sanitize_plain_text,
};
use crate::commands::CommandCache;
use crate::config::{
    ContextThresholds, StatusLineConfig, StatusLineStyle, StatusSegment, StatusSegmentKind,
};
use crate::protocol::{
    HitRegionAction, ResolvedTheme, SessionMode, StatusLineInput, StatusLineOutput,
    SurfaceHitRegion,
};

const YOLO_MODE_PRIORITY: i32 = 110;

/// Stateful statusline engine owning the shared [`CommandCache`].
#[derive(Debug, Default, Clone)]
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

    /// Renders `input` into ANSI SGR lines and clickable regions, resolving any configured command
    /// segments via the shared TTL cache.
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

        Ok(render_statusline_output(&config, input, &command_outputs))
    }
}

/// Renders a single ANSI SGR statusline string from already-resolved command outputs.
pub fn render_statusline_line(
    config: &StatusLineConfig,
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
) -> String {
    render_statusline_output(config, input, command_outputs)
        .lines
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// Renders a single ANSI SGR statusline string and its clickable regions from already-resolved
/// command outputs.
pub fn render_statusline_output(
    config: &StatusLineConfig,
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
) -> StatusLineOutput {
    let theme = crate::protocol::resolve_theme(&input.theme);
    let model_display = sanitize_plain_text(input.model_display());
    let raw_status = sanitize_plain_text(&input.status);
    let status = ParsedStatus::parse(&raw_status);
    let separator = sanitize_plain_text(&input.glyphs.status_separator);
    let ctx = RenderContext {
        model_display: &model_display,
        session_mode: input.session_mode,
        used_tokens: input.context.used_tokens,
        context_window: input.context.window_size,
        status,
        expanded: input.expanded,
        width: input.width,
        separator: &separator,
        ascii: input.glyphs.ascii,
        nerd: input.glyphs.nerd,
        command_outputs,
    };

    let rendered = match config.style {
        StatusLineStyle::Pill => pill::render_pill_bar(config, &ctx, &theme),
        StatusLineStyle::Plain => plain::render_plain_bar(config, &ctx, &theme),
        StatusLineStyle::Powerline => powerline::render_powerline_bar(config, &ctx, &theme),
    };

    StatusLineOutput {
        lines: vec![render_ansi_line(&rendered.spans)],
        regions: rendered.regions,
    }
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
    session_mode: Option<SessionMode>,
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

struct CollectedSlot<T> {
    label: String,
    overhead: usize,
    payload: T,
}

struct SegmentSlot<T> {
    label: String,
    overhead: usize,
    priority: i32,
    action: Option<HitRegionAction>,
    payload: T,
}

#[derive(Default)]
struct RenderedBar {
    spans: Vec<StyledSpan>,
    regions: Vec<SurfaceHitRegion>,
    width: usize,
}

impl RenderedBar {
    fn push_span(&mut self, span: StyledSpan) {
        self.width += span.width();
        self.spans.push(span);
    }

    fn extend_spans(&mut self, spans: impl IntoIterator<Item = StyledSpan>) {
        for span in spans {
            self.push_span(span);
        }
    }

    fn append(&mut self, other: Self) {
        let col_offset = self.width;
        self.spans.extend(other.spans);
        self.width += other.width;
        for mut region in other.regions {
            let Some(shifted) = usize::from(region.col)
                .checked_add(col_offset)
                .and_then(|c| u16::try_from(c).ok())
            else {
                continue;
            };
            region.col = shifted;
            self.regions.push(region);
        }
    }

    fn push_region(&mut self, action: Option<&HitRegionAction>, build: impl FnOnce(&mut Self)) {
        let start = self.width;
        build(self);
        let width = self.width - start;
        if let Some(action) = action
            && width > 0
            && let (Ok(col), Ok(width)) = (u16::try_from(start), u16::try_from(width))
        {
            self.regions.push(SurfaceHitRegion {
                row: 0,
                col,
                width,
                height: 1,
                action: action.clone(),
            });
        }
    }
}

struct RenderedSegment {
    style: Style,
    semantic_bg: Option<Color>,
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
    gap_style: Style,
}

fn render_bar<T>(
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    layout: BarLayout,
    collect: impl Fn(&StatusSegment) -> Option<CollectedSlot<T>>,
    build: impl Fn(&[SegmentSlot<T>], Side) -> RenderedBar,
) -> RenderedBar {
    let collect_slot = |segment: &StatusSegment| {
        let slot = collect(segment)?;
        Some(SegmentSlot {
            label: slot.label,
            overhead: slot.overhead,
            priority: effective_slot_priority(segment, ctx),
            action: segment_action(&segment.kind),
            payload: slot.payload,
        })
    };
    let mut left_slots: Vec<_> = config.left.iter().filter_map(&collect_slot).collect();
    let mut right_slots: Vec<_> = config.right.iter().filter_map(&collect_slot).collect();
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

    let left = build(&left_slots, Side::Left);
    let right = build(&right_slots, Side::Right);
    if left.spans.is_empty() && right.spans.is_empty() {
        let mut bar = RenderedBar::default();
        if let Some(fill) = layout.pad_fill {
            pad_to_width(&mut bar, ctx.width, fill);
        }
        return bar;
    }

    let min_gap = if left.spans.is_empty() {
        0
    } else {
        layout.min_gap
    };
    let mut bar = RenderedBar::default();
    if layout.leading_pad {
        bar.push_span(StyledSpan::styled(" ", layout.gap_style));
    }
    bar.append(left);

    append_right_aligned(
        &mut bar,
        right,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: layout.trailing_pad,
            min_gap,
            gap_style: layout.gap_style,
        },
    );
    if let Some(fill) = layout.pad_fill {
        pad_to_width(&mut bar, ctx.width, fill);
    }

    bar
}

fn effective_slot_priority(segment: &StatusSegment, ctx: &RenderContext<'_>) -> i32 {
    if segment.priority.is_none()
        && segment.kind == StatusSegmentKind::Mode
        && ctx.session_mode == Some(SessionMode::Yolo)
    {
        YOLO_MODE_PRIORITY
    } else {
        segment.effective_priority()
    }
}

fn segment_action(kind: &StatusSegmentKind) -> Option<HitRegionAction> {
    match kind {
        StatusSegmentKind::Context => Some(HitRegionAction::SlashCommand {
            command: "/context".to_owned(),
        }),
        StatusSegmentKind::Model
        | StatusSegmentKind::Mode
        | StatusSegmentKind::Expanded
        | StatusSegmentKind::Status
        | StatusSegmentKind::Command(_) => None,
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

fn append_right_aligned(bar: &mut RenderedBar, right: RenderedBar, opts: RightAlignOpts) {
    if right.spans.is_empty() {
        return;
    }
    let total = usize::from(opts.width);
    let pad = total
        .saturating_sub(bar.width)
        .saturating_sub(right.width)
        .saturating_sub(opts.trailing_pad);
    let gap_len = pad.max(opts.min_gap);
    if gap_len > 0 {
        bar.push_span(StyledSpan::styled(" ".repeat(gap_len), opts.gap_style));
    }
    bar.append(right);
}

fn pad_to_width(bar: &mut RenderedBar, width: u16, fill_style: Style) {
    let target = usize::from(width);
    if bar.width < target {
        bar.push_span(StyledSpan::styled(
            " ".repeat(target - bar.width),
            fill_style,
        ));
    }
}

fn render_text_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, RenderedSegment)> {
    let override_style = resolved_segment_override(segment, theme);
    let (label, default_style, ansi_spans, semantic_bg) = match &segment.kind {
        StatusSegmentKind::Model => {
            let mut style = Style::default().add_effect(Effects::BOLD);
            if let Some(fg) = theme.border_focused.fg.or(theme.status_bar.fg) {
                style = style.fg(fg);
            }
            (ctx.model_display.to_owned(), style, Vec::new(), None)
        }

        StatusSegmentKind::Mode => {
            let mode = ctx.session_mode?;
            let label = format_mode_label(mode, ctx.ascii).to_owned();
            let base = mode_accent_style(mode, theme).unwrap_or(theme.muted);
            let (style, bg) = if mode == SessionMode::Yolo {
                (base.add_effect(Effects::BOLD), base.fg)
            } else {
                (base, None)
            };
            (label, style, Vec::new(), bg)
        }

        StatusSegmentKind::Context => match resolve_context_usage(thresholds, ctx, theme) {
            ContextUsage::Percent { pct, tier_style } => {
                (format!("Ctx: {pct}%"), tier_style, Vec::new(), None)
            }
            ContextUsage::Tokens(used) => {
                (format!("Ctx: {used}"), theme.status_bar, Vec::new(), None)
            }
        },

        StatusSegmentKind::Expanded => {
            if !ctx.expanded {
                return None;
            }
            ("expanded".to_owned(), theme.muted, Vec::new(), None)
        }

        StatusSegmentKind::Status => match ctx.status {
            ParsedStatus::Idle => return None,
            ParsedStatus::Thinking => ("thinking".to_owned(), theme.tool_running, Vec::new(), None),
            ParsedStatus::Streaming => ("streaming".to_owned(), theme.tool_ok, Vec::new(), None),
            ParsedStatus::RunningTool(name) => {
                (name.to_owned(), theme.tool_running, Vec::new(), None)
            }
        },

        StatusSegmentKind::Command(cmd) => {
            let (plain, ansi_spans) = resolve_command_segment(cmd, ctx, override_style)?;
            (plain, Style::default(), ansi_spans, None)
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
            semantic_bg,
            override_style,
            ansi_spans,
        },
    ))
}

fn resolved_segment_override(segment: &StatusSegment, theme: &ResolvedTheme) -> Option<Style> {
    let theme_override = match &segment.kind {
        StatusSegmentKind::Model => theme.model,
        StatusSegmentKind::Expanded => theme.expanded,
        StatusSegmentKind::Command(_) => theme.command,
        StatusSegmentKind::Mode | StatusSegmentKind::Context | StatusSegmentKind::Status => None,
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

const fn format_mode_label(mode: SessionMode, ascii: bool) -> &'static str {
    match mode {
        SessionMode::Auto => "Auto",
        SessionMode::Plan => "Plan",
        SessionMode::Manual => "Manual",
        SessionMode::Yolo => {
            if ascii {
                "! YOLO"
            } else {
                "⚠ YOLO"
            }
        }
    }
}

const fn mode_accent_style(mode: SessionMode, theme: &ResolvedTheme) -> Option<Style> {
    match mode {
        SessionMode::Auto => None,
        SessionMode::Plan => Some(theme.border_focused),
        SessionMode::Manual => Some(theme.tool_running),
        SessionMode::Yolo => Some(theme.tool_error),
    }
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
