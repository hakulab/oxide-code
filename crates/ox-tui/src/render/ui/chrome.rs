//! Activity, notice, steering, hint, and status chrome rendering.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};
use ox_core::agent::SteeringMessage;
use ox_core::message::ContentBlock;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::hint_separator;
use super::primitives::{CHROME_LEFT_RAIL, format_session_mode_badge, inset_left};
use super::transcript;
use crate::app::{
    App, AppStatus, SessionTarget, SideChatState, TaskState, TranscriptEntry,
    current_turn_running_tools, format_elapsed_compact,
};
use crate::input::keymap::{CommandId, KeyChord, KeySequence, Keymap};
use crate::notices::{Notice, NoticeSeverity};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{
    WrapOptions, clamp_wrapped_lines, ellipsis_str, truncate_spans_to_width, truncate_to_width,
    wrap_owned_line,
};
use crate::style::config::{
    InputBorderStyle, LayoutSlot, TuiConfig, TuiGlyphsConfig, format_attachment_chip,
};
use crate::style::theme::RenderCtx;

const MAX_HINT_ROWS: usize = 2;
const MAX_PENDING_STEERING_ROWS: usize = 8;
const MIN_SHARED_STEERING_COLS: usize = 16;
const ACTIVITY_MESSAGE_GAP: usize = 2;
const JUMP_PILL_GAP: usize = 2;
const MIN_STATUS_MESSAGE_COLS: usize = 12;
const MIN_NARROW_STATUS_MESSAGE_COLS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusMessageKind {
    Notice,
    ActionHint,
    Tip,
}

impl StatusMessageKind {
    const fn can_stack(self) -> bool {
        matches!(self, Self::Notice)
    }

    const fn hit_target(self) -> Option<HitTarget> {
        match self {
            Self::Notice => Some(HitTarget::NoticeBar),
            Self::ActionHint | Self::Tip => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BottomMessagePlacement {
    Hidden,
    Inline,
    DedicatedRow,
}

#[derive(Clone, Copy)]
pub(super) struct AboveInputChromePlan<'a> {
    activity: Option<&'a ActivityParts<'a>>,
    steering: Option<PendingSteeringPlan>,
    message: Option<&'a StatusMessageParts<'a>>,
    message_placement: BottomMessagePlacement,
    height: u16,
}

impl AboveInputChromePlan<'_> {
    pub(super) const fn height(&self) -> u16 {
        self.height
    }
}

#[derive(Clone, Copy)]
pub(super) struct AboveInputChromeRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) ctx: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
    pub(super) plan: AboveInputChromePlan<'a>,
    pub(super) pending_steering: &'a [SteeringMessage],
    pub(super) show_jump_pill: bool,
    pub(super) chrome_area: Option<Rect>,
    pub(super) transcript_area: Option<Rect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingSteeringPlan {
    pub(super) visible_items: usize,
    pub(super) overflow_count: usize,
}

impl PendingSteeringPlan {
    pub(super) fn height(self) -> u16 {
        let rows = self.visible_items + usize::from(self.overflow_count > 0);
        u16::try_from(rows).unwrap_or(u16::MAX)
    }
}

pub(super) fn plan_pending_steering(
    queued_len: usize,
    max_height: u16,
) -> Option<PendingSteeringPlan> {
    let cap = MAX_PENDING_STEERING_ROWS.min(usize::from(max_height));
    if queued_len == 0 || cap == 0 {
        return None;
    }
    if queued_len <= cap {
        Some(PendingSteeringPlan {
            visible_items: queued_len,
            overflow_count: 0,
        })
    } else {
        let visible_items = cap - 1;
        Some(PendingSteeringPlan {
            visible_items,
            overflow_count: queued_len - visible_items,
        })
    }
}

pub(super) fn render_header(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    show_side_badge: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let sep = &config.glyphs.status_separator;
    let model = crate::sanitize_body_line(app.model_display_name());
    let ox_w = "ox".width();

    let side_badge = show_side_badge
        .then(|| build_header_side_badge(app, config, ascii))
        .flatten();
    let show_mode_in_header = config.input.border == InputBorderStyle::None
        || !config.layout.slots.contains(&LayoutSlot::Input);
    let mode_badge = show_mode_in_header
        .then(|| app.visible_session_mode())
        .flatten()
        .map(|mode| format_session_mode_badge(mode, ctx, ascii));
    let mode_badge_w = mode_badge.map_or(0, |(text, _)| 1 + text.width());
    let side_badge_w = side_badge.as_deref().map_or(0, str::width);
    let perm_badge = (*app.focused_target() == SessionTarget::Root)
        .then(|| build_unfocused_permission_badge(app, ascii))
        .flatten();
    let perm_badge_w = perm_badge.as_ref().map_or(0, |(text, _)| 1 + text.width());

    if ox_w + sep.width() >= width {
        let fitted = truncate_to_width("ox", width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, ctx.theme.overlay.title))),
            area,
        );
        return;
    }

    let mut spans = vec![
        Span::styled("ox", ctx.theme.overlay.title),
        Span::styled(sep.clone(), ctx.theme.chrome.muted),
    ];
    let reserve_mode = mode_badge_w > 0 && ox_w + sep.width() + mode_badge_w <= width;
    let mode_reserved = if reserve_mode { mode_badge_w } else { 0 };
    let reserve_perm =
        perm_badge_w > 0 && ox_w + sep.width() + mode_reserved + perm_badge_w + 4 <= width;
    let perm_reserved = if reserve_perm { perm_badge_w } else { 0 };
    let reserve_side = side_badge_w > 0
        && ox_w + sep.width() + mode_reserved + perm_reserved + side_badge_w + 4 <= width;
    let side_reserved = if reserve_side { side_badge_w } else { 0 };
    let after_ox = width - ox_w - sep.width() - mode_reserved - perm_reserved - side_reserved;
    let cwd = app.cwd().map(crate::sanitize_body_line);
    if let Some(cwd) = cwd.as_deref()
        && (model.width() + sep.width() + cwd.width() <= after_ox
            || model.width() + sep.width() + 4 <= after_ox)
    {
        let cwd_budget = after_ox - model.width() - sep.width();
        spans.push(Span::styled(model.into_owned(), ctx.theme.chrome.muted));
        spans.push(Span::styled(sep.clone(), ctx.theme.chrome.muted));
        spans.push(Span::styled(
            truncate_to_width(cwd, cwd_budget, ascii),
            ctx.theme.chrome.muted,
        ));
    } else if after_ox > 0 {
        spans.push(Span::styled(
            truncate_to_width(&model, after_ox, ascii),
            ctx.theme.chrome.muted,
        ));
    }
    if reserve_side && let Some(badge) = side_badge {
        let badge_style = if app.side_chat().is_some_and(SideChatState::is_streaming) {
            ctx.theme.tool.running
        } else {
            ctx.theme.overlay.title
        };
        spans.push(Span::styled(badge, badge_style));
    }
    if reserve_perm && let Some((text, target)) = perm_badge {
        spans.push(Span::raw(" "));
        push_unfocused_permission_badge(&mut spans, text, target, ctx, area, hits);
    }
    if reserve_mode && let Some((text, style)) = mode_badge {
        spans.push(Span::raw(" "));
        let col_offset: usize = spans.iter().map(Span::width).sum();
        let pill_w = text.width();
        spans.push(Span::styled(text, style));
        hits.push_row_span(area, 0, col_offset, pill_w, HitTarget::SessionModeBadge);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn build_header_side_badge(app: &App, config: &TuiConfig, ascii: bool) -> Option<String> {
    let bullet = if ascii { " * " } else { " • " };
    if let Some(diff) = app.diff_pane() {
        if diff.loading {
            let spinner = config.glyphs.spinner_frame(app.spinner_tick());
            Some(format!("{bullet}{spinner} Diff"))
        } else {
            Some(format!("{bullet}Diff"))
        }
    } else {
        app.side_chat().map(|side| {
            if side.is_streaming() {
                let spinner = config.glyphs.spinner_frame(app.spinner_tick());
                format!("{bullet}{spinner} Side")
            } else {
                format!("{bullet}Side")
            }
        })
    }
}

pub(super) fn render_session_breadcrumb(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let root_label = if ascii { "<- Root" } else { "← Root" };
    let chevron = if ascii { " > " } else { " › " };
    let esc_label = "[Esc back]";

    let target_label = match app.focused_target() {
        SessionTarget::Root => {
            render_root_permission_banner(app, ctx, ascii, width, frame, area, hits);
            return;
        }
        SessionTarget::Subagent(name) => {
            let clean_name = crate::sanitize_body_line(name);
            let state_text = format_subagent_breadcrumb_state(app, name, config);
            format!("subagent: {clean_name} ({state_text})")
        }
        SessionTarget::Attached(id) => {
            let clean_id = crate::sanitize_body_line(id);
            format!("session: {clean_id}")
        }
    };

    let perm_badge = build_unfocused_permission_badge(app, ascii);
    let esc_w = esc_label.width();
    let perm_w = perm_badge.as_ref().map_or(0, |(text, _)| text.width() + 2);
    let right_w = esc_w + perm_w;

    let mut spans: Vec<Span<'static>> = Vec::new();
    let root_w = root_label.width();
    if root_w > width {
        let fitted = truncate_to_width(root_label, width, ascii);
        let fitted_w = fitted.width();
        spans.push(Span::styled(fitted, ctx.theme.overlay.title));
        hits.push_row_span(area, 0, 0, fitted_w, HitTarget::SessionBreadcrumbRoot);
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    spans.push(Span::styled(root_label.to_owned(), ctx.theme.overlay.title));
    hits.push_row_span(area, 0, 0, root_w, HitTarget::SessionBreadcrumbRoot);

    let show_right = root_w + chevron.width() + 4 + right_w + 2 <= width;
    let show_esc_only = !show_right && root_w + chevron.width() + 4 + esc_w + 2 <= width;
    let right_reserved = if show_right {
        right_w + 2
    } else if show_esc_only {
        esc_w + 2
    } else {
        0
    };
    let left_budget = width.saturating_sub(root_w + right_reserved);
    if left_budget > chevron.width() {
        spans.push(Span::styled(chevron.to_owned(), ctx.theme.chrome.muted));
        let label_budget = left_budget.saturating_sub(chevron.width());
        spans.push(Span::styled(
            truncate_to_width(&target_label, label_budget, ascii),
            ctx.theme.overlay.item,
        ));
    }

    let used_left: usize = spans.iter().map(Span::width).sum();
    if show_right || show_esc_only {
        let needed = if show_right { right_w } else { esc_w };
        let gap = width.saturating_sub(used_left + needed);
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
        }
        if show_right && let Some((text, target)) = perm_badge {
            push_unfocused_permission_badge(&mut spans, text, target, ctx, area, hits);
            spans.push(Span::raw("  "));
        }
        let esc_col: usize = spans.iter().map(Span::width).sum();
        spans.push(Span::styled(esc_label.to_owned(), ctx.theme.chrome.muted));
        hits.push_row_span(area, 0, esc_col, esc_w, HitTarget::SessionBreadcrumbRoot);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_root_permission_banner(
    app: &App,
    ctx: RenderCtx<'_>,
    ascii: bool,
    width: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let Some((text, target)) = build_unfocused_permission_badge(app, ascii) else {
        return;
    };
    let fitted = truncate_to_width(&text, width, ascii);
    let badge_w = fitted.width();
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fitted,
            ctx.theme.tool.running.add_modifier(Modifier::BOLD),
        ))),
        area,
    );
    hits.push_row_span(
        area,
        0,
        0,
        badge_w,
        HitTarget::FocusPendingPermission(target),
    );
}

fn format_subagent_breadcrumb_state(app: &App, name: &str, config: &TuiConfig) -> String {
    match app.subagent_task(name).map(|r| &r.state) {
        Some(TaskState::Running(_)) => {
            let spinner = config.glyphs.spinner_frame(app.spinner_tick());
            format!("{spinner} running")
        }
        Some(TaskState::Waiting) => "waiting".to_owned(),
        Some(TaskState::Completed) => "completed".to_owned(),
        Some(TaskState::Cancelled) => "cancelled".to_owned(),
        Some(TaskState::Failed(_)) => "failed".to_owned(),
        None => {
            if app.active_session().is_busy() {
                let spinner = config.glyphs.spinner_frame(app.spinner_tick());
                format!("{spinner} running")
            } else {
                "completed".to_owned()
            }
        }
    }
}

fn build_unfocused_permission_badge(app: &App, ascii: bool) -> Option<(String, SessionTarget)> {
    let (count, first) = app.unfocused_pending_permission_summary();
    let first = first?;
    let icon = if ascii { "!" } else { "⚠" };
    let text = if count == 1 {
        let label = match first {
            SessionTarget::Root => Cow::Borrowed("Root"),
            SessionTarget::Subagent(name) => crate::sanitize_body_line(name),
            SessionTarget::Attached(id) => crate::sanitize_body_line(id),
        };
        format!("{icon} {label} needs permission")
    } else {
        format!("{icon} {count} permissions pending")
    };
    Some((text, first.clone()))
}

fn push_unfocused_permission_badge(
    spans: &mut Vec<Span<'static>>,
    text: String,
    target: SessionTarget,
    ctx: RenderCtx<'_>,
    area: Rect,
    hits: &mut HitMap,
) {
    let col_offset: usize = spans.iter().map(Span::width).sum();
    let badge_w = text.width();
    spans.push(Span::styled(
        text,
        ctx.theme.tool.running.add_modifier(Modifier::BOLD),
    ));
    hits.push_row_span(
        area,
        0,
        col_offset,
        badge_w,
        HitTarget::FocusPendingPermission(target),
    );
}

pub(super) fn prepare_contextual_hint(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
) -> Option<Vec<Line<'static>>> {
    let ascii = config.glyphs.is_ascii();
    let tip = build_tip_parts(app, ctx, config, ascii)?;
    let width = usize::from(ctx.width);
    if width == 0 {
        return Some(Vec::new());
    }

    let badge = tip.badge;
    let badge_w = badge.width();
    let body_spans = vec![
        Span::styled(tip.message.into_owned(), tip.message_style),
        Span::styled(hint_separator(ascii), ctx.theme.chrome.border),
        Span::styled("Esc dismiss", ctx.theme.chrome.muted),
    ];

    // Reserve 1 separator column plus 2 columns so wide CJK glyphs fit beside the badge.
    let mut wrapped = if width >= badge_w + 3 {
        wrap_owned_line(
            Line::from(body_spans),
            &WrapOptions::new(width).initial_indent(vec![badge, Span::raw(" ")]),
        )
    } else if width >= badge_w {
        let mut lines = vec![Line::from(badge)];
        lines.extend(wrap_owned_line(
            Line::from(body_spans),
            &WrapOptions::new(width),
        ));
        lines
    } else {
        let mut spans = Vec::with_capacity(body_spans.len() + 2);
        spans.push(badge);
        spans.push(Span::raw(" "));
        spans.extend(body_spans);
        wrap_owned_line(Line::from(spans), &WrapOptions::new(width))
    };

    clamp_wrapped_lines(
        &mut wrapped,
        MAX_HINT_ROWS,
        width,
        ctx.theme.chrome.muted,
        ascii,
    );
    Some(wrapped)
}

pub(super) fn prepared_hint_height(lines: Option<&[Line<'static>]>) -> u16 {
    lines.map_or(0, |rows| u16::try_from(rows.len()).unwrap_or(1).max(1))
}

pub(super) fn render_hints(prepared_hint: Option<&[Line<'static>]>, frame: &mut Frame, area: Rect) {
    let Some(wrapped) = prepared_hint else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(Paragraph::new(wrapped.to_vec()), area);
}

struct TipParts<'a> {
    badge: Span<'static>,
    message: Cow<'a, str>,
    message_style: Style,
}

fn build_tip_parts<'a>(
    app: &'a App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    ascii: bool,
) -> Option<TipParts<'a>> {
    let hint = app.active_hint()?;
    Some(TipParts {
        badge: contextual_hint_badge(ctx, &config.glyphs.tip, ascii),
        message: crate::sanitize_body_line(&hint.text),
        message_style: ctx.theme.overlay.item,
    })
}

fn contextual_hint_badge(ctx: RenderCtx<'_>, tip_glyph: &str, ascii: bool) -> Span<'static> {
    let sanitized = crate::sanitize_body_line(tip_glyph);
    let glyph = sanitized.trim();
    let label: Cow<'static, str> = if glyph.is_empty() {
        Cow::Borrowed("Tip")
    } else {
        Cow::Owned(format!("{glyph} Tip"))
    };
    if ascii {
        Span::styled(format!("[{label}]"), ctx.theme.overlay.title)
    } else if let Some(bg) = ctx
        .theme
        .chrome
        .status_bar
        .bg
        .filter(|&color| color != Color::Reset)
    {
        Span::styled(
            format!(" {label} "),
            Style::default().bg(bg).patch(ctx.theme.overlay.title),
        )
    } else {
        Span::styled(label, ctx.theme.overlay.title)
    }
}

pub(super) struct ActivityParts<'a> {
    spinner: &'a str,
    spinner_prefix: String,
    label: String,
    elapsed: Option<String>,
    detach_hint: Option<String>,
}

enum ActivityFit {
    SpinnerOnly,
    Full,
    LabelAndElapsed,
    TruncatedLabelAndElapsed { label_budget: usize },
    LabelOnly { label_budget: usize },
}

impl<'a> ActivityParts<'a> {
    fn new(
        spinner: &'a str,
        label: String,
        elapsed_secs: Option<u64>,
        tool_secs: Option<u64>,
        detach_hint: Option<String>,
    ) -> Self {
        let elapsed = elapsed_secs.map(|secs| {
            let formatted = format_elapsed_compact(Duration::from_secs(secs));
            if tool_secs.is_some_and(|tool| tool >= 1 && secs.saturating_sub(tool) >= 2) {
                format!(" (turn {formatted})")
            } else {
                format!(" ({formatted})")
            }
        });
        Self {
            spinner,
            spinner_prefix: format!("{spinner} "),
            label,
            elapsed,
            detach_hint,
        }
    }

    fn natural_width(&self) -> usize {
        self.spinner_prefix.width()
            + self.label.width()
            + self.elapsed.as_deref().map_or(0, str::width)
            + self.detach_hint.as_deref().map_or(0, str::width)
    }

    fn fit(&self, max_width: usize) -> ActivityFit {
        let prefix_w = self.spinner_prefix.width();
        if prefix_w >= max_width {
            return ActivityFit::SpinnerOnly;
        }
        let remaining = max_width - prefix_w;
        let label_w = self.label.width();
        let elapsed_w = self.elapsed.as_deref().map_or(0, str::width);
        let detach_w = self.detach_hint.as_deref().map_or(0, str::width);
        if self.detach_hint.is_some() && label_w + elapsed_w + detach_w <= remaining {
            ActivityFit::Full
        } else if self.elapsed.is_some() && label_w + elapsed_w <= remaining {
            ActivityFit::LabelAndElapsed
        } else if self.elapsed.is_some() && elapsed_w + 4 <= remaining {
            ActivityFit::TruncatedLabelAndElapsed {
                label_budget: remaining - elapsed_w,
            }
        } else {
            ActivityFit::LabelOnly {
                label_budget: remaining,
            }
        }
    }

    fn rendered_width(&self, max_width: usize) -> usize {
        let prefix_w = self.spinner_prefix.width();
        match self.fit(max_width) {
            ActivityFit::SpinnerOnly | ActivityFit::TruncatedLabelAndElapsed { .. } => max_width,
            ActivityFit::Full => self.natural_width(),
            ActivityFit::LabelAndElapsed => {
                prefix_w + self.label.width() + self.elapsed.as_deref().map_or(0, str::width)
            }
            ActivityFit::LabelOnly { .. } => (prefix_w + self.label.width()).min(max_width),
        }
    }
}

pub(super) fn build_activity_parts<'a>(
    app: &App,
    config: &'a TuiConfig,
) -> Option<ActivityParts<'a>> {
    let waiting_for_approval = app.active_permission_prompt().is_some();
    let (label, tool_secs) = match app.status() {
        AppStatus::Idle => return None,
        _ if waiting_for_approval => ("Waiting for approval...".to_owned(), None),
        AppStatus::Thinking | AppStatus::Streaming => ("Thinking...".to_owned(), None),
        AppStatus::RunningTool(name) => {
            if let Some((summary_label, max_secs)) =
                running_tools_summary(app.entries(), app.task_clock_now())
            {
                (summary_label, max_secs)
            } else {
                (running_tool_label(name), None)
            }
        }
        AppStatus::Compacting {
            attempt,
            max_attempts,
            ..
        } => {
            let text = if *attempt <= 1 {
                "Compacting context...".to_owned()
            } else {
                format!("Compacting context (attempt {attempt}/{max_attempts})...")
            };
            (text, None)
        }
    };
    let spinner = config.glyphs.spinner_frame(app.spinner_tick());
    let sep = &config.glyphs.status_separator;
    let detach_hint = (!waiting_for_approval
        && app.can_detach_running_task()
        && !app.is_detach_confirm_pending())
    .then(|| {
        app.keymap()
            .sequences_for(CommandId::DetachTask)
            .into_iter()
            .next()
            .map(|seq| format!("{sep}{seq} background"))
    })
    .flatten();
    Some(ActivityParts::new(
        spinner,
        label,
        app.elapsed_turn_secs(),
        tool_secs,
        detach_hint,
    ))
}

pub(super) fn build_side_chat_activity_parts<'a>(
    app: &App,
    side: &SideChatState,
    config: &'a TuiConfig,
) -> ActivityParts<'a> {
    let now = app.task_clock_now();
    let (label, tool_secs) = running_tools_summary(&side.entries, now)
        .unwrap_or_else(|| ("Thinking...".to_owned(), None));
    ActivityParts::new(
        config.glyphs.spinner_frame(app.spinner_tick()),
        label,
        side.elapsed_turn_secs(now),
        tool_secs,
        None,
    )
}

fn running_tools_summary(
    entries: &[TranscriptEntry],
    now: Instant,
) -> Option<(String, Option<u64>)> {
    let mut count = 0usize;
    let mut latest_name: Option<&str> = None;
    let mut max_elapsed_secs: Option<u64> = None;

    for (name, started_at) in current_turn_running_tools(entries) {
        count += 1;
        if latest_name.is_none() {
            latest_name = Some(name);
        }
        if let Some(start) = started_at {
            let secs = now.saturating_duration_since(start).as_secs();
            max_elapsed_secs = max_elapsed_secs.max(Some(secs));
        }
    }

    latest_name.map(|name| {
        let label = if count > 1 {
            format!("Running {count} tools...")
        } else {
            running_tool_label(name)
        };
        (label, max_elapsed_secs)
    })
}

fn running_tool_label(name: &str) -> String {
    let name = crate::sanitize_body_line(name);
    format!("Running {name}...")
}

pub(super) fn plan_above_input_chrome<'a>(
    activity: Option<&'a ActivityParts<'a>>,
    queued_steering_len: usize,
    message: Option<&'a StatusMessageParts<'a>>,
    rail_width: u16,
    max_height: u16,
) -> AboveInputChromePlan<'a> {
    let rail_w = usize::from(rail_width);
    let activity_rows = u16::from(activity.is_some());
    let raw_steering_budget = max_height.saturating_sub(activity_rows);
    let raw_steering = plan_pending_steering(queued_steering_len, raw_steering_budget);

    let (steering, message_placement) = if raw_steering.is_some() {
        match message {
            Some(msg)
                if MIN_SHARED_STEERING_COLS + ACTIVITY_MESSAGE_GAP + msg.natural_width()
                    <= rail_w =>
            {
                (raw_steering, BottomMessagePlacement::Inline)
            }
            Some(msg) if msg.kind.can_stack() && max_height >= activity_rows.saturating_add(1) => {
                let reduced_budget = raw_steering_budget.saturating_sub(1);
                let reduced_steering = plan_pending_steering(queued_steering_len, reduced_budget);
                let placement = if activity.is_none() && reduced_steering.is_none() {
                    BottomMessagePlacement::Inline
                } else {
                    BottomMessagePlacement::DedicatedRow
                };
                (reduced_steering, placement)
            }
            _ => (raw_steering, BottomMessagePlacement::Hidden),
        }
    } else {
        let placement = match (activity, message) {
            (None, Some(_)) => BottomMessagePlacement::Inline,
            (Some(act), Some(msg))
                if act.natural_width() + ACTIVITY_MESSAGE_GAP + msg.natural_width() <= rail_w =>
            {
                BottomMessagePlacement::Inline
            }
            (Some(_), Some(msg)) if msg.kind.can_stack() && max_height >= 2 => {
                BottomMessagePlacement::DedicatedRow
            }
            _ => BottomMessagePlacement::Hidden,
        };
        (None, placement)
    };

    let left_rows = activity_rows.saturating_add(steering.map_or(0, PendingSteeringPlan::height));
    let dedicated_rows = u16::from(message_placement == BottomMessagePlacement::DedicatedRow);
    let height = left_rows.saturating_add(dedicated_rows).max(1);

    AboveInputChromePlan {
        activity,
        steering,
        message,
        message_placement,
        height,
    }
}

pub(super) fn render_above_input_chrome(
    render: AboveInputChromeRenderCtx<'_>,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    let ascii = render.config.glyphs.is_ascii();
    let Some(chrome_area) = render
        .chrome_area
        .filter(|area| area.width > 0 && area.height > 0)
    else {
        if render.show_jump_pill {
            render_jump_pill_overlay_fallback(render, ascii, frame, hits);
        }
        return;
    };

    let rail_area = inset_left(chrome_area, CHROME_LEFT_RAIL);
    let bottom_y = chrome_area.bottom() - 1;
    let bottom_left_end =
        render_above_input_left_flow(render, chrome_area, rail_area, bottom_y, ascii, frame);

    let msg_x = match (render.plan.message_placement, render.plan.message) {
        (BottomMessagePlacement::Inline | BottomMessagePlacement::DedicatedRow, Some(msg)) => {
            let msg_start_x = match (render.plan.message_placement, bottom_left_end) {
                (BottomMessagePlacement::Inline, Some(left_end)) => {
                    left_end.saturating_add(u16::try_from(ACTIVITY_MESSAGE_GAP).unwrap_or(0))
                }
                _ => rail_area.x,
            };
            let msg_w = rail_area.right().saturating_sub(msg_start_x);
            let msg_area = Rect::new(msg_start_x, bottom_y, msg_w, 1);
            render_status_message(msg, render.ctx, ascii, frame, msg_area, hits).map(|rect| rect.x)
        }
        _ => None,
    };

    if render.show_jump_pill {
        render_above_input_jump_pill(
            render,
            BottomRailGeometry {
                chrome_area,
                rail_area,
                bottom_y,
                bottom_left_end,
                msg_x,
            },
            ascii,
            frame,
            hits,
        );
    }
}

#[derive(Clone, Copy)]
struct BottomRailGeometry {
    chrome_area: Rect,
    rail_area: Rect,
    bottom_y: u16,
    bottom_left_end: Option<u16>,
    msg_x: Option<u16>,
}

fn render_above_input_left_flow(
    render: AboveInputChromeRenderCtx<'_>,
    chrome_area: Rect,
    rail_area: Rect,
    bottom_y: u16,
    ascii: bool,
    frame: &mut Frame,
) -> Option<u16> {
    let rail_w = usize::from(rail_area.width);
    let left_limit_y = if render.plan.message_placement == BottomMessagePlacement::DedicatedRow
        && chrome_area.height > 1
    {
        bottom_y
    } else {
        chrome_area.bottom()
    };
    let inline_right_reserve = match (render.plan.message_placement, render.plan.message) {
        (BottomMessagePlacement::Inline, Some(msg)) => {
            ACTIVITY_MESSAGE_GAP.saturating_add(msg.natural_width())
        }
        _ => 0,
    };

    let mut next_y = chrome_area.y;
    let mut bottom_left_end = None;

    if let Some(activity) = render.plan.activity
        && next_y < left_limit_y
    {
        let on_bottom = next_y == bottom_y;
        let row_w = if on_bottom && inline_right_reserve > 0 {
            u16::try_from(activity.natural_width())
                .unwrap_or(rail_area.width)
                .min(rail_area.width)
        } else {
            rail_area.width
        };
        let row_area = Rect::new(rail_area.x, next_y, row_w, 1);
        render_activity_indicator(activity, render.ctx, ascii, frame, row_area);
        if on_bottom {
            let rendered_w = activity.rendered_width(usize::from(row_w));
            let end_offset = u16::try_from(rendered_w).unwrap_or(row_w).min(row_w);
            bottom_left_end = Some(rail_area.x.saturating_add(end_offset));
        }
        next_y = next_y.saturating_add(1);
    }

    if let Some(steering_plan) = render.plan.steering
        && rail_w > 0
        && next_y < left_limit_y
    {
        let available_rows = usize::from(left_limit_y.saturating_sub(next_y));
        let visible_items = steering_plan
            .visible_items
            .min(render.pending_steering.len())
            .min(available_rows);
        let show_overflow = steering_plan.overflow_count > 0 && visible_items < available_rows;
        let style = render.ctx.theme.chrome.muted;
        let glyphs = &render.config.glyphs;
        let mut att_idx = render.app.transcript_attachment_count();

        for item in &render.pending_steering[..visible_items] {
            let on_bottom = next_y == bottom_y;
            let budget = if on_bottom {
                rail_w.saturating_sub(inline_right_reserve)
            } else {
                rail_w
            };
            let row_spans = build_pending_steering_row(item, &mut att_idx, render.ctx, glyphs);
            let fitted = truncate_spans_to_width(row_spans, budget, ascii, style);
            let rendered_w: usize = fitted.iter().map(Span::width).sum();
            let row_area = Rect::new(rail_area.x, next_y, rail_area.width, 1);
            frame.render_widget(Paragraph::new(Line::from(fitted)), row_area);
            if on_bottom {
                let end_offset = u16::try_from(rendered_w)
                    .unwrap_or(rail_area.width)
                    .min(rail_area.width);
                bottom_left_end = Some(rail_area.x.saturating_add(end_offset));
            }
            next_y = next_y.saturating_add(1);
        }

        if show_overflow {
            let on_bottom = next_y == bottom_y;
            let budget = if on_bottom {
                rail_w.saturating_sub(inline_right_reserve)
            } else {
                rail_w
            };
            let ellipsis = ellipsis_str(ascii);
            let overflow = format!("  {ellipsis} +{} more queued", steering_plan.overflow_count);
            let fitted = truncate_to_width(&overflow, budget, ascii);
            let rendered_w = fitted.width();
            let row_area = Rect::new(rail_area.x, next_y, rail_area.width, 1);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(fitted, style))),
                row_area,
            );
            if on_bottom {
                let end_offset = u16::try_from(rendered_w)
                    .unwrap_or(rail_area.width)
                    .min(rail_area.width);
                bottom_left_end = Some(rail_area.x.saturating_add(end_offset));
            }
        }
    }

    bottom_left_end
}

fn render_above_input_jump_pill(
    render: AboveInputChromeRenderCtx<'_>,
    geom: BottomRailGeometry,
    ascii: bool,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    let (label, style) =
        transcript::build_jump_to_bottom_pill(render.app.scroll_state(), render.ctx, ascii);
    let pill_w = u16::try_from(label.width()).unwrap_or(0);
    let jump_gap = u16::try_from(JUMP_PILL_GAP).unwrap_or(0);
    let min_x = geom
        .bottom_left_end
        .map_or(geom.rail_area.x, |end| end.saturating_add(jump_gap));
    let max_end = geom.msg_x.map_or_else(
        || {
            geom.chrome_area
                .right()
                .saturating_sub(u16::from(geom.chrome_area.width > 1))
        },
        |x| x.saturating_sub(jump_gap),
    );

    if pill_w > 0 && min_x.saturating_add(pill_w) <= max_end {
        let centered_x = geom
            .chrome_area
            .x
            .saturating_add(geom.chrome_area.width.saturating_sub(pill_w) / 2);
        let pill_x = centered_x.clamp(min_x, max_end - pill_w);
        let pill_rect = Rect::new(pill_x, geom.bottom_y, pill_w, 1);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(label, style))),
            pill_rect,
        );
        hits.push(pill_rect, HitTarget::JumpToBottom);
    } else if let Some(transcript_area) = render.transcript_area {
        transcript::render_jump_to_bottom_pill_overlay(
            &label,
            style,
            HitTarget::JumpToBottom,
            ascii,
            frame,
            transcript_area,
            hits,
        );
    }
}

fn render_jump_pill_overlay_fallback(
    render: AboveInputChromeRenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    if let Some(transcript_area) = render.transcript_area {
        let (label, style) =
            transcript::build_jump_to_bottom_pill(render.app.scroll_state(), render.ctx, ascii);
        transcript::render_jump_to_bottom_pill_overlay(
            &label,
            style,
            HitTarget::JumpToBottom,
            ascii,
            frame,
            transcript_area,
            hits,
        );
    }
}

pub(super) fn render_activity_indicator(
    parts: &ActivityParts<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }
    let fit = parts.fit(width);
    if matches!(fit, ActivityFit::SpinnerOnly) {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(parts.spinner, width, ascii),
                ctx.theme.tool.running,
            ))),
            area,
        );
        return;
    }

    let mut spans = vec![Span::styled(
        parts.spinner_prefix.clone(),
        ctx.theme.tool.running,
    )];
    match fit {
        ActivityFit::SpinnerOnly => unreachable!(),
        ActivityFit::Full => {
            spans.push(Span::styled(parts.label.clone(), ctx.theme.overlay.title));
            if let Some(secs_text) = &parts.elapsed {
                spans.push(Span::styled(secs_text.clone(), ctx.theme.chrome.muted));
            }
            if let Some(detach_hint) = &parts.detach_hint {
                spans.push(Span::styled(detach_hint.clone(), ctx.theme.chrome.muted));
            }
        }
        ActivityFit::LabelAndElapsed => {
            spans.push(Span::styled(parts.label.clone(), ctx.theme.overlay.title));
            if let Some(secs_text) = &parts.elapsed {
                spans.push(Span::styled(secs_text.clone(), ctx.theme.chrome.muted));
            }
        }
        ActivityFit::TruncatedLabelAndElapsed { label_budget } => {
            spans.push(Span::styled(
                truncate_to_width(&parts.label, label_budget, ascii),
                ctx.theme.overlay.title,
            ));
            if let Some(secs_text) = &parts.elapsed {
                spans.push(Span::styled(secs_text.clone(), ctx.theme.chrome.muted));
            }
        }
        ActivityFit::LabelOnly { label_budget } => {
            spans.push(Span::styled(
                truncate_to_width(&parts.label, label_budget, ascii),
                ctx.theme.overlay.title,
            ));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn build_pending_steering_row(
    msg: &SteeringMessage,
    att_idx: &mut usize,
    ctx: RenderCtx<'_>,
    glyphs: &TuiGlyphsConfig,
) -> Vec<Span<'static>> {
    let prefix = if glyphs.is_ascii() {
        "> Queued: "
    } else {
        "↳ Queued: "
    };
    let muted = ctx.theme.chrome.muted;
    let chip_style = ctx.theme.attachment_chip_style();

    let mut body_spans: Vec<Span<'static>> = Vec::new();
    for block in msg.display_content() {
        match block {
            ContentBlock::Text { text } => {
                if let Some(collapsed) = crate::sanitize_single_line_text(text) {
                    if !body_spans.is_empty() {
                        body_spans.push(Span::styled(" ", muted));
                    }
                    body_spans.push(Span::styled(collapsed, muted));
                }
            }
            ContentBlock::Attachment {
                media_type,
                filename,
                ..
            } => {
                *att_idx += 1;
                if !body_spans.is_empty() {
                    body_spans.push(Span::styled(" ", muted));
                }
                let chip =
                    format_attachment_chip(media_type, filename.as_deref(), *att_idx, Some(glyphs));
                body_spans.push(Span::styled(chip, chip_style));
            }
            _ => {}
        }
    }

    if body_spans.is_empty() {
        vec![Span::styled(prefix.trim_end().to_owned(), muted)]
    } else {
        let mut spans = Vec::with_capacity(body_spans.len() + 1);
        spans.push(Span::styled(prefix.to_owned(), muted));
        spans.extend(body_spans);
        spans
    }
}

pub(super) struct StatusMessageParts<'a> {
    kind: StatusMessageKind,
    prefix_spans: Vec<Span<'static>>,
    prefix_width: usize,
    message: Cow<'a, str>,
    message_style: Style,
    elapsed_text: Option<String>,
    hint_text: Option<String>,
    extra_text: Option<String>,
}

impl StatusMessageParts<'_> {
    fn natural_width(&self) -> usize {
        self.prefix_width
            + self.message.width()
            + self.elapsed_text.as_deref().map_or(0, str::width)
            + self.hint_text.as_deref().map_or(0, str::width)
            + self.extra_text.as_deref().map_or(0, str::width)
            + 1
    }
}

pub(super) fn build_notice_parts<'a>(
    app: &'a App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
) -> Option<StatusMessageParts<'a>> {
    let primary = app.notices().primary()?;
    let ascii = config.glyphs.is_ascii();
    let (indicator, indicator_style, message_style) =
        notice_indicator_and_styles(primary, ctx, config, app.spinner_tick(), ascii);
    let elapsed_text = primary.started_at.map(|start| {
        format!(
            " ({})",
            format_elapsed_compact(app.task_clock_now().saturating_duration_since(start))
        )
    });
    let sep = &config.glyphs.status_separator;
    let hint_text = primary
        .action_hint
        .as_deref()
        .map(|hint| format!("{sep}{}", crate::sanitize_body_line(hint)));
    let extra = app.notices().len().saturating_sub(1);
    let extra_text = (extra > 0).then(|| format!(" (+{extra})"));
    let prefix = format!("{indicator} ");
    let prefix_width = prefix.width();
    Some(StatusMessageParts {
        kind: StatusMessageKind::Notice,
        prefix_spans: vec![Span::styled(prefix, indicator_style)],
        prefix_width,
        message: crate::sanitize_body_line(&primary.message),
        message_style,
        elapsed_text,
        hint_text,
        extra_text,
    })
}

pub(super) fn build_status_message_parts<'a>(
    app: &'a App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    has_pending_steering: bool,
    include_tip: bool,
) -> Option<StatusMessageParts<'a>> {
    if let Some(notice) = build_notice_parts(app, ctx, config) {
        return Some(notice);
    }

    if has_pending_steering && let Some(hint) = steer_interrupt_hint(app) {
        return Some(StatusMessageParts {
            kind: StatusMessageKind::ActionHint,
            prefix_spans: Vec::new(),
            prefix_width: 0,
            message: Cow::Owned(hint),
            message_style: ctx.theme.chrome.muted,
            elapsed_text: None,
            hint_text: None,
            extra_text: None,
        });
    }

    let ascii = config.glyphs.is_ascii();
    if include_tip && let Some(tip) = build_tip_parts(app, ctx, config, ascii) {
        let prefix_spans = vec![tip.badge, Span::raw(" ")];
        let prefix_width = prefix_spans.iter().map(Span::width).sum();
        return Some(StatusMessageParts {
            kind: StatusMessageKind::Tip,
            prefix_spans,
            prefix_width,
            message: tip.message,
            message_style: tip.message_style,
            elapsed_text: None,
            hint_text: Some(format!("{}Esc dismiss", hint_separator(ascii))),
            extra_text: None,
        });
    }

    None
}

fn steer_interrupt_hint(app: &App) -> Option<String> {
    if app.active_session().is_read_only() {
        return None;
    }
    let keymap = app.keymap();
    let label = if app.input().is_empty() {
        keymap
            .compact_label(CommandId::DismissOverlay)
            .or_else(|| preferred_steer_interrupt_label(keymap, app.keyboard_enhancement()))
    } else {
        preferred_steer_interrupt_label(keymap, app.keyboard_enhancement())
    };
    label.map(|label| format!("{label} send now"))
}

fn preferred_steer_interrupt_label(keymap: &Keymap, keyboard_enhancement: bool) -> Option<String> {
    let sequences = keymap.sequences_for(CommandId::SteerInterrupt);
    let chosen = if keyboard_enhancement {
        sequences.first()
    } else {
        sequences
            .iter()
            .find(|seq| !is_ctrl_enter(seq))
            .or_else(|| sequences.first())
    };
    chosen.map(ToString::to_string)
}

fn is_ctrl_enter(seq: &KeySequence) -> bool {
    matches!(
        seq.chords(),
        [KeyChord {
            code: KeyCode::Enter,
            modifiers,
        }] if *modifiers == KeyModifiers::CONTROL
    )
}

#[derive(Clone, Copy)]
struct MessageSuffixFlags {
    elapsed: bool,
    hint: bool,
    extra: bool,
}

pub(super) fn render_status_message(
    parts: &StatusMessageParts<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> Option<Rect> {
    let area_width = usize::from(area.width);
    if area_width == 0 || area.height == 0 {
        return None;
    }

    // Reserve 1 trailing column when space allows so wide glyphs in `prefix_spans` never clip the
    // last character off the right edge.
    let right_margin = usize::from(area_width > 1);
    let width = area_width - right_margin;
    let spans = fit_status_message_spans(parts, width, ascii, ctx.theme.chrome.muted);

    let content_w: usize = spans.iter().map(Span::width).sum();
    let max_pill_w = area.width.saturating_sub(u16::from(area.width > 1));
    let pill_w = u16::try_from(content_w)
        .unwrap_or(max_pill_w)
        .min(max_pill_w);
    let pill_x = area.x.saturating_add(max_pill_w.saturating_sub(pill_w));
    let pill_area = Rect::new(pill_x, area.y, pill_w, 1);
    if let Some(target) = parts.kind.hit_target() {
        hits.push(pill_area, target);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), pill_area);
    Some(pill_area)
}

fn fit_status_message_spans(
    parts: &StatusMessageParts<'_>,
    width: usize,
    ascii: bool,
    muted: Style,
) -> Vec<Span<'static>> {
    let prefix_w = parts.prefix_width;
    if prefix_w >= width {
        let mut spans = parts.prefix_spans.clone();
        spans.push(Span::styled(
            parts.message.as_ref().to_owned(),
            parts.message_style,
        ));
        return truncate_spans_to_width(spans, width, ascii, parts.message_style);
    }

    let msg_w = parts.message.width();
    let elapsed_w = parts.elapsed_text.as_deref().map_or(0, str::width);
    let hint_w = parts.hint_text.as_deref().map_or(0, str::width);
    let extra_w = parts.extra_text.as_deref().map_or(0, str::width);

    let tiers = [
        (
            MessageSuffixFlags {
                elapsed: true,
                hint: true,
                extra: true,
            },
            elapsed_w + hint_w + extra_w,
            MIN_STATUS_MESSAGE_COLS,
        ),
        (
            MessageSuffixFlags {
                elapsed: true,
                hint: false,
                extra: true,
            },
            elapsed_w + extra_w,
            MIN_NARROW_STATUS_MESSAGE_COLS,
        ),
        (
            MessageSuffixFlags {
                elapsed: false,
                hint: false,
                extra: true,
            },
            extra_w,
            MIN_NARROW_STATUS_MESSAGE_COLS,
        ),
    ];

    for (flags, suffix_w, min_msg) in tiers {
        if prefix_w + msg_w + suffix_w <= width {
            return build_status_message_spans(
                parts,
                parts.message.as_ref().to_owned(),
                flags,
                muted,
            );
        }
        if prefix_w + min_msg + suffix_w <= width {
            let msg_budget = width - prefix_w - suffix_w;
            return build_status_message_spans(
                parts,
                truncate_to_width(&parts.message, msg_budget, ascii),
                flags,
                muted,
            );
        }
    }

    let msg_budget = width - prefix_w;
    build_status_message_spans(
        parts,
        truncate_to_width(&parts.message, msg_budget, ascii),
        MessageSuffixFlags {
            elapsed: false,
            hint: false,
            extra: false,
        },
        muted,
    )
}

fn notice_indicator_and_styles<'a>(
    notice: &Notice,
    ctx: RenderCtx<'_>,
    config: &'a TuiConfig,
    spinner_tick: usize,
    ascii: bool,
) -> (&'a str, Style, Style) {
    let accent_style = ctx.theme.chrome_accent_style();
    let message_style = match notice.severity {
        NoticeSeverity::Error => ctx.theme.tool.error,
        NoticeSeverity::Danger => ctx.theme.tool.error.add_modifier(Modifier::BOLD),
        NoticeSeverity::Warn => ctx.theme.tool.running,
        NoticeSeverity::Accent => accent_style,
        NoticeSeverity::Info if notice.spinner => ctx.theme.overlay.title,
        NoticeSeverity::Info => ctx.theme.chrome.muted,
    };
    if notice.spinner {
        let indicator_style = match notice.severity {
            NoticeSeverity::Error | NoticeSeverity::Danger => ctx.theme.tool.error,
            NoticeSeverity::Accent => accent_style,
            NoticeSeverity::Warn | NoticeSeverity::Info => ctx.theme.tool.running,
        };
        return (
            config.glyphs.spinner_frame(spinner_tick),
            indicator_style,
            message_style,
        );
    }
    let glyph = match notice.severity {
        NoticeSeverity::Error => config.glyphs.tool_error.as_str(),
        NoticeSeverity::Danger | NoticeSeverity::Warn if ascii => "!",
        NoticeSeverity::Danger | NoticeSeverity::Warn => "⚠",
        NoticeSeverity::Accent | NoticeSeverity::Info if ascii => "*",
        NoticeSeverity::Accent => "◆",
        NoticeSeverity::Info => "·",
    };
    (glyph, message_style, message_style)
}

fn build_status_message_spans(
    parts: &StatusMessageParts<'_>,
    message: String,
    flags: MessageSuffixFlags,
    muted_style: Style,
) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(parts.prefix_spans.len() + 4);
    spans.extend(parts.prefix_spans.iter().cloned());
    spans.push(Span::styled(message, parts.message_style));
    if flags.elapsed
        && let Some(elapsed) = &parts.elapsed_text
    {
        spans.push(Span::styled(elapsed.clone(), muted_style));
    }
    if flags.hint
        && let Some(hint) = &parts.hint_text
    {
        spans.push(Span::styled(hint.clone(), muted_style));
    }
    if flags.extra
        && let Some(badge) = &parts.extra_text
    {
        spans.push(Span::styled(badge.clone(), muted_style));
    }
    spans
}
