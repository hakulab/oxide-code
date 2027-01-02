//! Standalone ANSI statusline rendering engine for `StatusLineStyle` layouts.

mod pill;
mod plain;
mod powerline;

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::color::{
    Color, Effects, Style, StyledSpan, parse_ansi_spans, render_ansi_line, resolve_theme_style,
    sanitize_plain_text,
};
use crate::commands::CommandCache;
use crate::config::{
    ContextThresholds, CostConfig, CostDisplayMode, DirConfig, ExpandedConfig, GitConfig,
    StatusLineConfig, StatusLineRow, StatusLineStyle, StatusSegment, StatusSegmentKind,
};
use crate::dir::{DirPaths, current_home_dir, format_dir};
use crate::git::{DEFAULT_GIT_COLD_WAIT, GitCache, GitInfo, ONCE_GIT_COLD_WAIT, find_git_repo};
use crate::protocol::{
    HitRegionAction, ResolvedTheme, SessionMode, StatusLineInput, StatusLineOutput,
    SurfaceHitRegion, TranscriptViewHintsInput, TranscriptViewMode,
};

const YOLO_MODE_PRIORITY: i32 = 110;
const DIR_NERD_ICON: &str = "\u{f024b}";
const GIT_NERD_ICON: &str = "\u{e0a0}";
const GIT_WORKTREE_NERD_ICON: &str = "\u{f062c}";

/// Stateful statusline engine owning the shared `CommandCache` and Git status cache.
#[derive(Debug, Clone)]
pub struct StatuslineEngine {
    cache: CommandCache,
    git_cache: GitCache,
    git_cold_wait: Duration,
}

impl Default for StatuslineEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl StatuslineEngine {
    /// Creates a new engine with default cache settings for daemon / stdio modes.
    pub fn new() -> Self {
        Self {
            cache: CommandCache::new(),
            git_cache: GitCache::new(),
            git_cold_wait: DEFAULT_GIT_COLD_WAIT,
        }
    }

    /// Creates a new engine tuned for one-shot `--once` CLI invocations.
    pub fn for_once() -> Self {
        Self {
            cache: CommandCache::new(),
            git_cache: GitCache::new(),
            git_cold_wait: ONCE_GIT_COLD_WAIT,
        }
    }

    /// Creates a new engine backed by `cache`.
    pub fn with_cache(cache: CommandCache) -> Self {
        Self {
            cache,
            git_cache: GitCache::new(),
            git_cold_wait: DEFAULT_GIT_COLD_WAIT,
        }
    }

    /// Creates a new engine backed by `git_cache` with a custom cold-wait budget.
    #[cfg(test)]
    pub(crate) fn with_git_cache(git_cache: GitCache, git_cold_wait: Duration) -> Self {
        Self {
            cache: CommandCache::new(),
            git_cache,
            git_cold_wait,
        }
    }

    /// Renders `input` into ANSI SGR lines and clickable regions, resolving any configured command
    /// and Git segments via the shared caches.
    pub async fn render(&self, input: &StatusLineInput) -> Result<StatusLineOutput, String> {
        let config = crate::protocol::parse_statusline_config(input)
            .map_err(|err| format!("invalid statusline config: {err}"))?;
        let rows = config.resolved_rows();

        let mut commands = Vec::new();
        let mut needs_git = false;
        let mut needs_dir = false;
        for seg in rows
            .iter()
            .flat_map(|row| row.left.iter().chain(row.right.iter()))
        {
            match &seg.kind {
                StatusSegmentKind::Command(cmd) => commands.push(cmd.as_slice()),
                StatusSegmentKind::Git => needs_git = true,
                StatusSegmentKind::Dir => needs_dir = true,
                StatusSegmentKind::Model
                | StatusSegmentKind::Mode
                | StatusSegmentKind::Context
                | StatusSegmentKind::Cost
                | StatusSegmentKind::Expanded
                | StatusSegmentKind::Status => {}
            }
        }
        let repo_loc = (needs_git || needs_dir)
            .then(|| find_git_repo(Path::new(&input.cwd)))
            .flatten();
        let (command_outputs, git_info) =
            tokio::join!(self.cache.resolve_commands(&input.cwd, &commands), async {
                if needs_git && let Some(loc) = repo_loc.as_ref() {
                    self.git_cache
                        .resolve_repo(loc, config.git.show_untracked, self.git_cold_wait)
                        .await
                } else {
                    None
                }
            });

        let git_root = needs_dir
            .then(|| repo_loc.as_ref().map(|loc| loc.repo_root.as_path()))
            .flatten();
        let main_repo_root = needs_dir
            .then(|| {
                repo_loc
                    .as_ref()
                    .and_then(|loc| loc.main_repo_root.as_deref())
            })
            .flatten();
        let home = current_home_dir();

        Ok(render_rows_with_env(
            &config,
            &rows,
            input,
            &command_outputs,
            RenderEnv {
                git_info: git_info.as_ref(),
                home: home.as_deref(),
                git_root,
                main_repo_root,
            },
        ))
    }
}

/// Pre-resolved environment and Git references passed into the statusline renderer.
#[derive(Default, Clone, Copy)]
pub(crate) struct RenderEnv<'a> {
    pub(crate) git_info: Option<&'a GitInfo>,
    pub(crate) home: Option<&'a Path>,
    pub(crate) git_root: Option<&'a Path>,
    pub(crate) main_repo_root: Option<&'a Path>,
}

/// Renders the first ANSI SGR statusline string from already-resolved command outputs.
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

/// Renders ANSI SGR statusline rows and clickable regions from already-resolved command outputs.
pub fn render_statusline_output(
    config: &StatusLineConfig,
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
) -> StatusLineOutput {
    render_statusline_output_with_git(config, input, command_outputs, None)
}

/// Renders ANSI SGR statusline rows and clickable regions with pre-resolved command and Git data.
pub fn render_statusline_output_with_git(
    config: &StatusLineConfig,
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
    git_info: Option<&GitInfo>,
) -> StatusLineOutput {
    let home = current_home_dir();
    render_statusline_output_with_env(
        config,
        input,
        command_outputs,
        RenderEnv {
            git_info,
            home: home.as_deref(),
            ..RenderEnv::default()
        },
    )
}

pub(crate) fn render_statusline_output_with_env(
    config: &StatusLineConfig,
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
    env: RenderEnv<'_>,
) -> StatusLineOutput {
    let rows = config.resolved_rows();
    render_rows_with_env(config, &rows, input, command_outputs, env)
}

fn render_rows_with_env(
    config: &StatusLineConfig,
    rows: &[StatusLineRow],
    input: &StatusLineInput,
    command_outputs: &BTreeMap<Vec<String>, String>,
    env: RenderEnv<'_>,
) -> StatusLineOutput {
    let theme = crate::protocol::resolve_theme(&input.theme);
    let model_display = sanitize_plain_text(input.model_display());
    let raw_effort = input.reasoning_effort.as_deref().map(sanitize_plain_text);
    let reasoning_effort = raw_effort
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty());
    let raw_status = sanitize_plain_text(&input.status);
    let status = ParsedStatus::parse(&raw_status);
    let separator = sanitize_plain_text(&input.glyphs.status_separator);
    let transcript_view = input.transcript_view.unwrap_or(if input.expanded {
        TranscriptViewMode::Expanded
    } else {
        TranscriptViewMode::Normal
    });
    let ctx = RenderContext {
        cwd: &input.cwd,
        env,
        model_display: &model_display,
        reasoning_effort,
        session_mode: input.session_mode,
        used_tokens: input.context.used_tokens,
        context_window: input.context.window_size,
        cost_usd: input.cost_usd,
        today_cost_usd: input.today_cost_usd,
        status,
        transcript_view,
        view_hints: input.view_hints.as_ref(),
        width: input.width,
        separator: &separator,
        ascii: input.glyphs.ascii,
        nerd: input.glyphs.nerd,
        command_outputs,
    };

    let mut lines = Vec::new();
    let mut regions = Vec::new();

    for row in rows {
        let rendered = match row.style.unwrap_or(config.style) {
            StatusLineStyle::Pill => pill::render_pill_bar(config, row, &ctx, &theme),
            StatusLineStyle::Plain => plain::render_plain_bar(config, row, &ctx, &theme),
            StatusLineStyle::Powerline => {
                powerline::render_powerline_bar(config, row, &ctx, &theme)
            }
        };
        if rendered.spans.is_empty() {
            continue;
        }
        let emitted_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        lines.push(render_ansi_line(&rendered.spans));
        for mut region in rendered.regions {
            region.row = emitted_row;
            regions.push(region);
        }
    }

    StatusLineOutput { lines, regions }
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
    cwd: &'a str,
    env: RenderEnv<'a>,
    model_display: &'a str,
    reasoning_effort: Option<&'a str>,
    session_mode: Option<SessionMode>,
    used_tokens: u64,
    context_window: Option<u64>,
    cost_usd: Option<f64>,
    today_cost_usd: Option<f64>,
    status: ParsedStatus<'a>,
    transcript_view: TranscriptViewMode,
    view_hints: Option<&'a TranscriptViewHintsInput>,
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
    sep_width: usize,
    min_gap: usize,
    gap_style: Style,
    pad_fill: Option<Style>,
}

struct CollectedSlot<T> {
    label: String,
    compact_label: Option<String>,
    overhead: usize,
    payload: T,
}

struct SegmentSlot<T> {
    label: String,
    compact_label: Option<String>,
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

struct SecondarySegment {
    label: String,
    action: Option<HitRegionAction>,
}

struct RenderedSegment {
    style: Style,
    accent_style: Option<Style>,
    override_style: Option<Style>,
    ansi_spans: Vec<StyledSpan>,
    secondary: Option<SecondarySegment>,
    is_plain: bool,
}

impl RenderedSegment {
    const fn semantic_bg(&self) -> Option<Color> {
        match self.accent_style {
            Some(style) => style.fg,
            None => None,
        }
    }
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
    min_gap: usize,
    gap_style: Style,
}

const fn transparent_bar_style(theme: &ResolvedTheme) -> Style {
    let mut style = theme.status_bar;
    style.bg = None;
    style
}

fn render_bar<T>(
    row: &StatusLineRow,
    ctx: &RenderContext<'_>,
    layout: BarLayout,
    collect: impl Fn(&StatusSegment) -> Option<CollectedSlot<T>>,
    shrink_slot: impl Fn(&mut SegmentSlot<T>) -> bool,
    build: impl Fn(&[SegmentSlot<T>], Side) -> RenderedBar,
) -> RenderedBar {
    let collect_slot = |segment: &StatusSegment| {
        let slot = collect(segment)?;
        Some(SegmentSlot {
            label: slot.label,
            compact_label: slot.compact_label,
            overhead: slot.overhead,
            priority: effective_slot_priority(segment, ctx),
            action: segment_action(&segment.kind),
            payload: slot.payload,
        })
    };
    let mut left_slots: Vec<_> = row.left.iter().filter_map(&collect_slot).collect();
    let mut right_slots: Vec<_> = row.right.iter().filter_map(&collect_slot).collect();
    fit_status_segments(
        &mut left_slots,
        &mut right_slots,
        FitBudget {
            available: usize::from(ctx.width),
            sep_width: layout.sep_width,
            min_gap: layout.min_gap,
            ascii: ctx.ascii,
        },
        shrink_slot,
    );

    let left = build(&left_slots, Side::Left);
    let right = build(&right_slots, Side::Right);
    if left.spans.is_empty() && right.spans.is_empty() {
        return RenderedBar::default();
    }

    let min_gap = if left.spans.is_empty() {
        0
    } else {
        layout.min_gap
    };
    let mut bar = RenderedBar::default();
    bar.append(left);

    append_right_aligned(
        &mut bar,
        right,
        RightAlignOpts {
            width: ctx.width,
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
    let command = match kind {
        StatusSegmentKind::Model => "/model",
        StatusSegmentKind::Dir => "/resume",
        StatusSegmentKind::Git => "/diff",
        StatusSegmentKind::Context => "/context",
        StatusSegmentKind::Cost => "/stats",
        StatusSegmentKind::Mode
        | StatusSegmentKind::Expanded
        | StatusSegmentKind::Status
        | StatusSegmentKind::Command(_) => return None,
    };
    Some(HitRegionAction::SlashCommand {
        command: command.to_owned(),
    })
}

fn fit_status_segments<T>(
    left: &mut Vec<SegmentSlot<T>>,
    right: &mut Vec<SegmentSlot<T>>,
    budget: FitBudget,
    shrink_slot: impl Fn(&mut SegmentSlot<T>) -> bool,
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
        while group_width(last, budget.sep_width) > budget.available && shrink_slot(&mut last[0]) {}
        if group_width(last, budget.sep_width) > budget.available
            && let Some(compact) = last[0].compact_label.take()
        {
            last[0].label = compact;
        }
        if group_width(last, budget.sep_width) > budget.available {
            if last[0].overhead >= budget.available {
                last.clear();
            } else {
                let max_label = budget.available - last[0].overhead;
                last[0].label = truncate_to_width(&last[0].label, max_label, budget.ascii);
            }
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
    let pad = total.saturating_sub(bar.width).saturating_sub(right.width);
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
    config: &StatusLineConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
    context_ascii_prefix: &str,
) -> Option<(String, Option<String>, RenderedSegment)> {
    let override_style = resolved_segment_override(segment, theme);
    let mut compact_label = None;
    let (label, default_style, ansi_spans, accent_style, is_plain) = match &segment.kind {
        StatusSegmentKind::Model => {
            let mut style = Style::default().add_effect(Effects::BOLD);
            if let Some(fg) = theme.border_focused.fg.or(theme.status_bar.fg) {
                style = style.fg(fg);
            }
            (
                ctx.model_display.to_owned(),
                style,
                Vec::new(),
                theme.selected.bg.map(|bg| Style::default().fg(bg)),
                false,
            )
        }

        StatusSegmentKind::Mode => {
            let mode = ctx.session_mode?;
            let label = format_mode_label(mode, ctx.ascii).to_owned();
            let accent = mode_accent_style(mode, theme);
            let base = accent.unwrap_or(theme.muted);
            let style = if mode == SessionMode::Yolo {
                base.add_effect(Effects::BOLD)
            } else {
                base
            };
            (label, style, Vec::new(), accent, false)
        }

        StatusSegmentKind::Dir => {
            let label = format_dir_label(ctx, config.dir)?;
            (label, theme.status_bar, Vec::new(), None, false)
        }

        StatusSegmentKind::Git => {
            let formatted = format_git_parts(ctx.env.git_info?, config.git, ctx)?;
            let label = formatted.label();
            let spans = if has_explicit_color(override_style) {
                Vec::new()
            } else {
                formatted.into_styled_spans(theme)
            };
            (label, theme.success, spans, None, false)
        }

        StatusSegmentKind::Context => {
            let usage = resolve_context_usage(config.context_thresholds, ctx, theme);
            let label = format_context_label(&usage, ctx, context_ascii_prefix);
            match usage {
                ContextUsage::Percent { tier_style, .. } => {
                    (label, tier_style, Vec::new(), Some(tier_style), false)
                }
                ContextUsage::Tokens(_) => (label, theme.status_bar, Vec::new(), None, false),
            }
        }

        StatusSegmentKind::Cost => {
            let (label, compact) = format_cost_label(config.cost, ctx)?;
            compact_label = compact;
            (label, theme.muted, Vec::new(), None, false)
        }

        StatusSegmentKind::Expanded => {
            let (label, style, accent_style, plain) =
                render_text_expanded(config.expanded, ctx, theme)?;
            (label, style, Vec::new(), accent_style, plain)
        }

        StatusSegmentKind::Status => {
            let (label, style) = render_text_status(ctx.status, theme)?;
            (label, style, Vec::new(), Some(style), false)
        }

        StatusSegmentKind::Command(cmd) => {
            let (plain, ansi_spans) = resolve_command_segment(cmd, ctx, override_style)?;
            (plain, Style::default(), ansi_spans, None, false)
        }
    };
    let style = match override_style {
        Some(ov) => default_style.patch(ov),
        None => default_style,
    };
    let secondary = match segment.kind {
        StatusSegmentKind::Model => ctx.reasoning_effort.map(|effort| SecondarySegment {
            label: effort.to_owned(),
            action: Some(HitRegionAction::SlashCommand {
                command: "/effort".to_owned(),
            }),
        }),
        _ => None,
    };
    Some((
        label,
        compact_label,
        RenderedSegment {
            style,
            accent_style,
            override_style,
            ansi_spans,
            secondary,
            is_plain,
        },
    ))
}

fn render_text_expanded(
    config: ExpandedConfig,
    ctx: &RenderContext<'_>,
    theme: &ResolvedTheme,
) -> Option<(String, Style, Option<Style>, bool)> {
    match ctx.transcript_view {
        TranscriptViewMode::Normal => {
            let label = format_view_hint(config, ctx)?;
            Some((label, theme.muted, None, true))
        }
        TranscriptViewMode::Expanded => Some(("EXPANDED".to_owned(), theme.muted, None, false)),
        TranscriptViewMode::Focus => Some((
            "FOCUS".to_owned(),
            theme.border_focused,
            Some(theme.border_focused),
            false,
        )),
    }
}

fn format_view_hint(config: ExpandedConfig, ctx: &RenderContext<'_>) -> Option<String> {
    if !config.show_hint {
        return None;
    }
    let hints = ctx.view_hints?;
    let mut parts = Vec::with_capacity(2);
    for (raw, verb) in [(&hints.expand, "expand"), (&hints.focus, "focus")] {
        if let Some(key) = raw
            .as_deref()
            .map(sanitize_plain_text)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("{key} {verb}"));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let sep = if ctx.ascii {
        " | "
    } else if ctx.separator.is_empty() {
        " · "
    } else {
        ctx.separator
    };
    Some(parts.join(sep))
}

fn resolved_segment_override(segment: &StatusSegment, theme: &ResolvedTheme) -> Option<Style> {
    let theme_override = match &segment.kind {
        StatusSegmentKind::Model => theme.model,
        StatusSegmentKind::Expanded => theme.expanded,
        StatusSegmentKind::Command(_) => theme.command,
        StatusSegmentKind::Mode
        | StatusSegmentKind::Dir
        | StatusSegmentKind::Git
        | StatusSegmentKind::Context
        | StatusSegmentKind::Cost
        | StatusSegmentKind::Status => None,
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

fn format_dir_label(ctx: &RenderContext<'_>, config: DirConfig) -> Option<String> {
    let path = format_dir(
        ctx.cwd,
        DirPaths {
            home: ctx.env.home,
            git_root: ctx.env.git_root,
            main_repo_root: ctx.env.main_repo_root,
        },
        config,
        ctx.ascii,
    )?;
    if !ctx.ascii && ctx.nerd {
        Some(format!("{DIR_NERD_ICON} {path}"))
    } else {
        Some(path)
    }
}

#[derive(Clone, Copy)]
enum GitPartKind {
    Branch,
    Conflict,
    Changes,
    AheadBehind,
}

struct GitPart {
    text: String,
    kind: GitPartKind,
    leading_space: bool,
}

struct FormattedGit {
    parts: Vec<GitPart>,
}

impl FormattedGit {
    fn label(&self) -> String {
        let mut label = String::new();
        for part in &self.parts {
            if part.leading_space {
                label.push(' ');
            }
            label.push_str(&part.text);
        }
        label
    }

    fn into_styled_spans(self, theme: &ResolvedTheme) -> Vec<StyledSpan> {
        let mut spans = Vec::with_capacity(self.parts.len() * 2);
        for part in self.parts {
            if part.leading_space {
                spans.push(StyledSpan::styled(" ", Style::default()));
            }
            let style = match part.kind {
                GitPartKind::Branch => theme.success,
                GitPartKind::Conflict => theme.tool_error,
                GitPartKind::Changes => theme.tool_running,
                GitPartKind::AheadBehind => theme.border_focused,
            };
            spans.push(StyledSpan::styled(part.text, style));
        }
        spans
    }
}

fn format_git_parts(
    info: &GitInfo,
    config: GitConfig,
    ctx: &RenderContext<'_>,
) -> Option<FormattedGit> {
    let branch_part = format_git_branch_part(info, config, ctx)?;

    let mut parts = vec![GitPart {
        text: branch_part,
        kind: GitPartKind::Branch,
        leading_space: false,
    }];

    if config.show_status {
        let has_conflicts = info.conflicts > 0;
        if has_conflicts {
            let conflicts = if config.show_counts {
                let count = info.conflicts;
                format!("={count}")
            } else {
                "=".to_owned()
            };
            parts.push(GitPart {
                text: conflicts,
                kind: GitPartKind::Conflict,
                leading_space: true,
            });
        }

        let change_counts = [
            ('+', info.staged),
            ('!', info.modified),
            (
                '?',
                if config.show_untracked {
                    info.untracked
                } else {
                    0
                },
            ),
        ];
        let mut changes = String::new();
        for (symbol, count) in change_counts {
            if count == 0 {
                continue;
            }
            if config.show_counts {
                if !changes.is_empty() {
                    changes.push(' ');
                }
                _ = write!(changes, "{symbol}{count}");
            } else {
                changes.push(symbol);
            }
        }
        if !changes.is_empty() {
            parts.push(GitPart {
                text: changes,
                kind: GitPartKind::Changes,
                leading_space: !has_conflicts || config.show_counts,
            });
        }
    }

    if config.show_ahead_behind {
        let (up, down) = if ctx.ascii {
            (">", "<")
        } else {
            ("↑", "↓")
        };
        let mut ab = String::new();
        let ahead = info.ahead;
        if ahead > 0 {
            _ = write!(ab, "{up}{ahead}");
        }
        let behind = info.behind;
        if behind > 0 {
            _ = write!(ab, "{down}{behind}");
        }
        if !ab.is_empty() {
            parts.push(GitPart {
                text: ab,
                kind: GitPartKind::AheadBehind,
                leading_space: true,
            });
        }
    }

    Some(FormattedGit { parts })
}

fn format_git_branch_part(
    info: &GitInfo,
    config: GitConfig,
    ctx: &RenderContext<'_>,
) -> Option<String> {
    let raw_branch = sanitize_plain_text(&info.branch);
    if raw_branch.is_empty() {
        return None;
    }
    let show_wt = config.show_worktree && info.is_worktree;
    let wt_name = show_wt
        .then(|| {
            info.worktree_name
                .as_deref()
                .map(sanitize_plain_text)
                .map(|s| s.trim().to_owned())
                .filter(|wt| {
                    !wt.is_empty()
                        && wt != raw_branch.as_ref()
                        && raw_branch.rsplit('/').next() != Some(wt.as_str())
                })
        })
        .flatten();

    let branch = match config.max_branch_len {
        Some(max_len) => truncate_to_width(&raw_branch, max_len.max(1), ctx.ascii),
        None => raw_branch.into_owned(),
    };
    let body = match wt_name {
        Some(wt) if ctx.ascii => format!("{wt} | {branch}"),
        Some(wt) => format!("{wt} · {branch}"),
        None => branch,
    };
    Some(if show_wt {
        if !ctx.ascii && ctx.nerd {
            format!("{GIT_WORKTREE_NERD_ICON} {body}")
        } else {
            format!("wt:{body}")
        }
    } else if !ctx.ascii && ctx.nerd {
        format!("{GIT_NERD_ICON} {body}")
    } else {
        body
    })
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

fn format_context_label(
    usage: &ContextUsage,
    ctx: &RenderContext<'_>,
    ascii_prefix: &str,
) -> String {
    match usage {
        ContextUsage::Percent { pct, .. } => {
            if ctx.ascii {
                format!("{ascii_prefix}{pct}%")
            } else {
                let icon = context_usage_icon(*pct, ctx.nerd);
                format!("{icon} {pct}%")
            }
        }
        ContextUsage::Tokens(used) => {
            if ctx.ascii {
                format!("{ascii_prefix}{used}")
            } else {
                let pct = if ctx.used_tokens == 0 { 0 } else { 50 };
                let icon = context_usage_icon(pct, ctx.nerd);
                format!("{icon} {used}")
            }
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

fn format_cost_label(
    cost: CostConfig,
    ctx: &RenderContext<'_>,
) -> Option<(String, Option<String>)> {
    let session_part = ctx
        .cost_usd
        .filter(|val| val.is_finite() && *val >= 0.005)
        .map(|val| format!("${val:.2}"));
    let today_part = ctx
        .today_cost_usd
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| {
            let display = if val < 0.005 { 0.0 } else { val };
            format!("Today: ${display:.2}")
        });
    let sep = if ctx.ascii { " | " } else { " · " };

    match cost.mode {
        CostDisplayMode::Session => session_part.map(|label| (label, None)),
        CostDisplayMode::Today => today_part.map(|label| (label, None)),
        CostDisplayMode::SessionAndToday => match (session_part, today_part) {
            (Some(session), Some(today)) => Some((format!("{session}{sep}{today}"), Some(session))),
            (Some(session), None) => Some((session, None)),
            (None, Some(today)) => Some((today, None)),
            (None, None) => None,
        },
    }
}

fn render_text_status(status: ParsedStatus<'_>, theme: &ResolvedTheme) -> Option<(String, Style)> {
    match status {
        ParsedStatus::Idle => None,
        ParsedStatus::Thinking => Some(("thinking".to_owned(), theme.tool_running)),
        ParsedStatus::Streaming => Some(("streaming".to_owned(), theme.tool_ok)),
        ParsedStatus::RunningTool(name) => Some((name.to_owned(), theme.tool_running)),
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
