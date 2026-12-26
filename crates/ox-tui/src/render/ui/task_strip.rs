//! Background task strip planning and rendering below the composer.

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::{HintItem, fit_hint_bar, hint_separator, nav_vertical_key};
use super::primitives::{disclosure_chevron, list_item_prefix, visible_window};
use crate::app::{
    App, BackgroundTaskRecord, FinishedTaskCounts, TaskState, TaskStripItem, format_elapsed_compact,
};
use crate::input::dismiss::DismissPolicy;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_spans_to_width, truncate_to_width};
use crate::style::config::{TaskStripSegment, TuiConfig, TuiGlyphsConfig};
use crate::style::theme::RenderCtx;

pub(super) struct TaskStripPlan {
    range: Range<usize>,
    show_top_overflow: bool,
    show_bottom_row: bool,
}

impl TaskStripPlan {
    pub(super) fn height(&self) -> u16 {
        let rows = self.range.len()
            + usize::from(self.show_top_overflow)
            + usize::from(self.show_bottom_row);
        u16::try_from(rows).unwrap_or(u16::MAX)
    }
}

pub(super) fn plan_task_strip(
    app: &App,
    config: &TuiConfig,
    max_height: u16,
) -> Option<TaskStripPlan> {
    let items = app.task_strip_items();
    let budget = usize::from(max_height);
    if items.is_empty() || budget == 0 {
        return None;
    }
    let max_visible = config.tasks.max_visible.max(1).min(items.len()).min(budget);
    let focused = app.is_task_strip_focused();
    let anchor = if focused {
        app.selected_task_strip_index().unwrap_or(0)
    } else {
        0
    };
    for visible in (1..=max_visible).rev() {
        let range = visible_window(items.len(), anchor, visible);
        let show_top_overflow = range.start > 0;
        let show_bottom_row = focused || range.end < items.len();
        let total = range.len() + usize::from(show_top_overflow) + usize::from(show_bottom_row);
        if total <= budget {
            return Some(TaskStripPlan {
                range,
                show_top_overflow,
                show_bottom_row,
            });
        }
    }

    let range = visible_window(items.len(), anchor, 1);
    let show_bottom_row = budget >= 2 && (focused || range.end < items.len());
    let show_top_overflow = budget >= 2 && !show_bottom_row && range.start > 0;
    Some(TaskStripPlan {
        range,
        show_top_overflow,
        show_bottom_row,
    })
}

pub(super) fn render_background_task_strip(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    plan: &TaskStripPlan,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let tasks = app.background_tasks();
    let items = app.task_strip_items();
    if width == 0 || height == 0 || items.is_empty() {
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let running_glyph = config.glyphs.tool_running_frame(app.spinner_tick());
    let focused = app.is_task_strip_focused();
    let selected_idx = focused.then(|| app.selected_task_strip_index()).flatten();
    let selected_item = selected_idx.and_then(|idx| items.get(idx).copied());
    let now = app.task_clock_now();
    let mut lines = Vec::with_capacity(usize::from(plan.height()));
    let mut row_y = 0usize;

    if plan.show_top_overflow {
        let arrow = if ascii { "^" } else { "↑" };
        let label = format!("  {arrow} {} more", plan.range.start);
        lines.push(Line::from(Span::styled(
            truncate_to_width(&label, width, ascii),
            ctx.theme.chrome.muted,
        )));
        row_y += 1;
    }

    let focus_cue = (!focused && !plan.show_bottom_row).then_some(if ascii {
        "Down focus"
    } else {
        "↓ focus"
    });

    for item_idx in plan.range.clone() {
        let selected = selected_idx == Some(item_idx);
        let prefix = list_item_prefix(selected, 2, ascii);
        let ellipsis_style = if selected {
            ctx.theme.overlay.selected
        } else {
            ctx.theme.chrome.muted
        };
        let row_focus_cue = (item_idx == plan.range.start)
            .then_some(focus_cue)
            .flatten();
        let (mut row_spans, hit_target) = match items[item_idx] {
            TaskStripItem::Task(record_idx) => {
                let task = &tasks[record_idx];
                let spans = build_task_row_spans(TaskRowView {
                    task,
                    ctx,
                    config,
                    prefix: &prefix,
                    running_glyph,
                    now,
                    row_width: width,
                    ellipsis_style,
                    focus_cue: row_focus_cue,
                    ascii,
                });
                (spans, HitTarget::TaskChip(record_idx))
            }
            TaskStripItem::FinishedGroup { expanded, counts } => {
                let mut spans = build_finished_group_spans(
                    &prefix,
                    &config.glyphs,
                    expanded,
                    counts,
                    ctx,
                    ascii,
                );
                if let Some(cue) = row_focus_cue {
                    append_right_aligned_if_fits(&mut spans, cue, width, ctx.theme.chrome.muted);
                }
                (spans, HitTarget::TaskFinishedToggle)
            }
        };
        if selected {
            for span in &mut row_spans {
                span.style = ctx.theme.overlay.selected;
            }
        }
        let rendered_spans = truncate_spans_to_width(row_spans, width, ascii, ellipsis_style);
        lines.push(Line::from(rendered_spans));
        if row_y < height {
            hits.push_row_span(area, row_y, 0, width, hit_target);
        }
        row_y += 1;
    }

    if plan.show_bottom_row {
        let hidden_below = items.len().saturating_sub(plan.range.end);
        lines.push(build_task_strip_footer_line(
            focused,
            selected_item,
            tasks,
            hidden_below,
            ctx,
            width,
            ascii,
        ));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

const ELAPSED_MIN_GAP: usize = 2;
const MIN_LEFT_COLS_WITH_ELAPSED: usize = 6;

#[derive(Clone, Copy)]
struct TaskRowView<'a> {
    task: &'a BackgroundTaskRecord,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    prefix: &'a str,
    running_glyph: &'a str,
    now: std::time::Instant,
    row_width: usize,
    ellipsis_style: ratatui::style::Style,
    focus_cue: Option<&'static str>,
    ascii: bool,
}

fn build_task_row_spans(view: TaskRowView<'_>) -> Vec<Span<'static>> {
    let TaskRowView {
        task,
        ctx,
        config,
        prefix,
        row_width,
        ascii,
        ..
    } = view;
    let ok_glyph = &config.glyphs.tool_ok;
    let error_glyph = &config.glyphs.tool_error;
    let sep = config.glyphs.status_separator.as_str();
    let sep_w = sep.width();
    let muted = ctx.theme.chrome.muted;
    let mut spans = vec![Span::styled(prefix.to_owned(), muted)];

    let name = crate::sanitize_body_line(&task.name).into_owned();
    let (icon, icon_style, name_style) = match task.state {
        TaskState::Running(_) => (
            view.running_glyph,
            ctx.theme.tool.running,
            ctx.theme.overlay.title,
        ),
        TaskState::Waiting => ("", muted, muted),
        TaskState::Completed => (ok_glyph.as_str(), ctx.theme.tool.ok, muted),
        TaskState::Cancelled => (error_glyph.as_str(), muted, muted),
        TaskState::Failed(_) => (
            error_glyph.as_str(),
            ctx.theme.tool.error,
            ctx.theme.tool.error,
        ),
    };
    if !icon.is_empty() {
        spans.push(Span::styled(format!("{icon} "), icon_style));
    }
    spans.push(Span::styled(name, name_style));

    let model_style = if matches!(task.state, TaskState::Running(_)) {
        ctx.theme.tool.body
    } else {
        muted
    };
    let summary_style = match &task.state {
        TaskState::Running(_) => ctx.theme.overlay.item,
        TaskState::Failed(_) => ctx.theme.tool.error,
        TaskState::Waiting | TaskState::Completed | TaskState::Cancelled => muted,
    };

    let mut summary_index = None;
    let mut elapsed_text = None;
    for &segment in &config.tasks.segments {
        match segment {
            TaskStripSegment::Model => {
                if let Some(model) = task.model() {
                    let model = crate::sanitize_body_line(model).into_owned();
                    spans.push(Span::styled(sep.to_owned(), muted));
                    spans.push(Span::styled(model, model_style));
                }
            }
            TaskStripSegment::Elapsed => {
                elapsed_text = Some(format_elapsed_compact(task.elapsed(view.now)));
            }
            TaskStripSegment::Summary => summary_index = Some(spans.len()),
        }
    }

    match &task.state {
        TaskState::Waiting => {
            spans.push(Span::styled(" (waiting)", muted));
        }
        TaskState::Cancelled => {
            spans.push(Span::styled(" (cancelled)", muted));
        }
        TaskState::Running(_) | TaskState::Completed | TaskState::Failed(_) => {}
    }

    let reserved = elapsed_text
        .as_ref()
        .map_or(0, |text| ELAPSED_MIN_GAP + text.width());
    let summary_budget =
        row_width.saturating_sub(spans.iter().map(Span::width).sum::<usize>() + reserved);
    if let Some(index) = summary_index
        && summary_budget >= sep_w + 2
        && let Some(detail) = task.live_summary()
    {
        let fitted = truncate_to_width(&detail, summary_budget - sep_w, ascii);
        spans.insert(index, Span::styled(sep.to_owned(), muted));
        spans.insert(index + 1, Span::styled(fitted, summary_style));
    }

    let Some(elapsed) = elapsed_text else {
        if let Some(cue) = view.focus_cue {
            append_right_aligned_if_fits(&mut spans, cue, row_width, muted);
        }
        return spans;
    };
    append_elapsed_and_cue(&mut spans, elapsed, view);

    spans
}

fn append_right_aligned_if_fits(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    row_width: usize,
    style: ratatui::style::Style,
) {
    let used_w: usize = spans.iter().map(Span::width).sum();
    if used_w + ELAPSED_MIN_GAP + text.width() <= row_width {
        let gap = row_width - used_w - text.width();
        spans.push(Span::styled(" ".repeat(gap), style));
        spans.push(Span::styled(text.to_owned(), style));
    }
}

fn append_elapsed_and_cue(spans: &mut Vec<Span<'static>>, elapsed: String, view: TaskRowView<'_>) {
    let muted = view.ctx.theme.chrome.muted;
    let left_w: usize = spans.iter().map(Span::width).sum();
    let right_text = if let Some(cue) = view.focus_cue {
        let cue_sep = hint_separator(view.ascii);
        let combined = format!("{elapsed}{cue_sep}{cue}");
        if left_w + ELAPSED_MIN_GAP + combined.width() <= view.row_width {
            combined
        } else {
            elapsed
        }
    } else {
        elapsed
    };
    let right_reserved = ELAPSED_MIN_GAP + right_text.width();
    if left_w + right_reserved > view.row_width {
        if view.row_width < view.prefix.width() + MIN_LEFT_COLS_WITH_ELAPSED + right_reserved {
            return;
        }
        *spans = truncate_spans_to_width(
            std::mem::take(spans),
            view.row_width - right_reserved,
            view.ascii,
            view.ellipsis_style,
        );
    }
    let gap = view.row_width - spans.iter().map(Span::width).sum::<usize>() - right_text.width();
    spans.push(Span::styled(" ".repeat(gap), muted));
    spans.push(Span::styled(right_text, muted));
}

fn build_finished_group_spans(
    prefix: &str,
    glyphs: &TuiGlyphsConfig,
    expanded: bool,
    counts: FinishedTaskCounts,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Span<'static>> {
    let muted = ctx.theme.chrome.muted;
    let mut spans = vec![
        Span::styled(prefix.to_owned(), muted),
        Span::styled(disclosure_chevron(glyphs, expanded), muted),
    ];

    let sep = hint_separator(ascii);
    let mut first = true;
    let mut push_part = |text: String, style| {
        if !first {
            spans.push(Span::styled(sep, muted));
        }
        first = false;
        spans.push(Span::styled(text, style));
    };

    let FinishedTaskCounts {
        completed,
        failed,
        cancelled,
    } = counts;
    if completed > 0 {
        push_part(format!("{completed} completed"), muted);
    }
    if failed > 0 {
        push_part(format!("{failed} failed"), ctx.theme.tool.error);
    }
    if cancelled > 0 {
        push_part(format!("{cancelled} cancelled"), muted);
    }
    spans
}

fn build_task_strip_footer_line(
    focused: bool,
    selected_item: Option<TaskStripItem>,
    tasks: &[BackgroundTaskRecord],
    hidden_below: usize,
    ctx: RenderCtx<'_>,
    width: usize,
    ascii: bool,
) -> Line<'static> {
    let muted = ctx.theme.chrome.muted;
    let down_arrow = if ascii { "v" } else { "↓" };

    if !focused {
        let prefix = format!("  {down_arrow} {hidden_below} more");
        let focus_hint = if ascii { "Down focus" } else { "↓ focus" };
        let items = [HintItem::new(focus_hint, 0)];
        return fit_hint_bar(Some((&prefix, muted)), &items, muted, width, ascii);
    }

    let nav = nav_vertical_key(ascii);
    let select_hint = format!("{nav} select");
    let back_hint = DismissPolicy::EscOrQ.hint_label("back");
    let mut items = Vec::with_capacity(5);
    if let Some(TaskStripItem::FinishedGroup { expanded, .. }) = selected_item {
        let enter_hint = if expanded {
            "Enter collapse"
        } else {
            "Enter expand"
        };
        items.extend([
            HintItem::new(&select_hint, 2),
            HintItem::new(enter_hint, 0),
            HintItem::new("x dismiss all", 3),
            HintItem::new(&back_hint, 1),
        ]);
    } else {
        let selected_task_active = match selected_item {
            Some(TaskStripItem::Task(idx)) => tasks.get(idx).map(BackgroundTaskRecord::is_active),
            _ => None,
        };
        items.push(HintItem::new(&select_hint, 2));
        items.push(HintItem::new("Enter open", 0));
        match selected_task_active {
            Some(true) => items.push(HintItem::new("k cancel", 3)),
            Some(false) => items.push(HintItem::new("x dismiss", 3)),
            None => {}
        }
        items.push(HintItem::new(&back_hint, 1));
    }
    if hidden_below > 0 {
        let prefix = format!("  {down_arrow} {hidden_below} more");
        fit_hint_bar(Some((&prefix, muted)), &items, muted, width, ascii)
    } else if width <= 2 {
        Line::default()
    } else {
        let inner = fit_hint_bar(None, &items, muted, width - 2, ascii);
        let mut spans = Vec::with_capacity(inner.spans.len() + 1);
        spans.push(Span::styled("  ", muted));
        spans.extend(inner.spans);
        Line::from(spans)
    }
}
