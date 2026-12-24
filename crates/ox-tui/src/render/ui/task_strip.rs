use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::{HintItem, fit_hint_bar, hint_separator, nav_vertical_key};
use super::primitives::{list_item_prefix, visible_window};
use super::{LayoutPlanInputs, reserved_rows_without_task_strip};
use crate::app::{
    App, BackgroundTaskRecord, FinishedTaskCounts, TaskState, TaskStripItem, format_elapsed_compact,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_spans_to_width, truncate_to_width};
use crate::style::config::{TaskStripSegment, TuiConfig};
use crate::style::theme::RenderCtx;

pub(super) struct TaskStripPlan {
    range: Range<usize>,
    show_top_overflow: bool,
    show_bottom_row: bool,
}

impl TaskStripPlan {
    fn height(&self) -> u16 {
        let rows = self.range.len()
            + usize::from(self.show_top_overflow)
            + usize::from(self.show_bottom_row);
        u16::try_from(rows).unwrap_or(u16::MAX)
    }
}

pub(super) fn planned_task_strip_height(app: &App, config: &TuiConfig, max_height: u16) -> u16 {
    plan_task_strip(app, config, max_height).map_or(0, |plan| plan.height())
}

pub(super) fn plan_task_strip_for_viewport(
    app: &App,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> Option<TaskStripPlan> {
    let budget = viewport_height.saturating_sub(reserved_rows_without_task_strip(inputs));
    let plan = plan_task_strip(app, inputs.config, budget);
    inputs.task_strip_height = plan.as_ref().map_or(0, TaskStripPlan::height);
    plan
}

fn plan_task_strip(app: &App, config: &TuiConfig, max_height: u16) -> Option<TaskStripPlan> {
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
    let has_summary_segment = config.tasks.segments.contains(&TaskStripSegment::Summary);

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

    for item_idx in plan.range.clone() {
        let selected = selected_idx == Some(item_idx);
        let prefix = list_item_prefix(selected, 2, ascii);
        let ellipsis_style = if selected {
            ctx.theme.overlay.selected
        } else {
            ctx.theme.chrome.muted
        };
        let (row_spans, hit_target) = match items[item_idx] {
            TaskStripItem::Task(record_idx) => {
                let task = &tasks[record_idx];
                let elapsed_text = format_elapsed_compact(task.elapsed(now));
                let core_w =
                    measure_task_row_core_width(task, config, running_glyph, &elapsed_text);
                let summary = has_summary_segment.then(|| task.live_summary()).flatten();
                let summary_budget = width.saturating_sub(prefix.width() + core_w);
                let spans = build_task_row_spans(TaskRowView {
                    task,
                    ctx,
                    config,
                    prefix: &prefix,
                    running_glyph,
                    elapsed_text: &elapsed_text,
                    summary: summary.as_deref(),
                    summary_budget,
                    selected,
                    ascii,
                });
                (spans, HitTarget::TaskChip(record_idx))
            }
            TaskStripItem::FinishedGroup { expanded, counts } => {
                let spans =
                    build_finished_group_spans(&prefix, expanded, counts, ctx, selected, ascii);
                (spans, HitTarget::TaskFinishedToggle)
            }
        };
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
            hidden_below,
            ctx,
            width,
            ascii,
        ));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn measure_task_row_core_width(
    task: &BackgroundTaskRecord,
    config: &TuiConfig,
    running_glyph: &str,
    elapsed_text: &str,
) -> usize {
    let icon_w = match &task.state {
        TaskState::Running(_) => running_glyph.width() + 1,
        TaskState::Waiting => 0,
        TaskState::Completed => config.glyphs.tool_ok.width() + 1,
        TaskState::Cancelled | TaskState::Failed(_) => config.glyphs.tool_error.width() + 1,
    };
    let mut width = icon_w + crate::sanitize_body_line(&task.name).width();
    for &segment in &config.tasks.segments {
        match segment {
            TaskStripSegment::Model => {
                if let Some(model) = task.model() {
                    width += 3 + crate::sanitize_body_line(model).width();
                }
            }
            TaskStripSegment::Elapsed => {
                width += 1 + elapsed_text.width();
            }
            TaskStripSegment::Summary => {}
        }
    }
    match &task.state {
        TaskState::Waiting => width += " (waiting)".width(),
        TaskState::Cancelled => width += " (cancelled)".width(),
        TaskState::Running(_) | TaskState::Completed | TaskState::Failed(_) => {}
    }
    width
}

#[derive(Clone, Copy)]
struct TaskRowView<'a> {
    task: &'a BackgroundTaskRecord,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    prefix: &'a str,
    running_glyph: &'a str,
    elapsed_text: &'a str,
    summary: Option<&'a str>,
    summary_budget: usize,
    selected: bool,
    ascii: bool,
}

fn build_task_row_spans(view: TaskRowView<'_>) -> Vec<Span<'static>> {
    let TaskRowView {
        task,
        ctx,
        config,
        prefix,
        running_glyph,
        elapsed_text,
        summary,
        summary_budget,
        selected,
        ascii,
    } = view;
    let ok_glyph = &config.glyphs.tool_ok;
    let error_glyph = &config.glyphs.tool_error;
    let mut spans = vec![Span::styled(prefix.to_owned(), ctx.theme.chrome.muted)];

    let name = crate::sanitize_body_line(&task.name).into_owned();
    match &task.state {
        TaskState::Running(_) => {
            spans.push(Span::styled(
                format!("{running_glyph} "),
                ctx.theme.tool.running,
            ));
            spans.push(Span::styled(name, ctx.theme.overlay.title));
        }
        TaskState::Waiting => {
            spans.push(Span::styled(name, ctx.theme.chrome.muted));
        }
        TaskState::Completed => {
            spans.push(Span::styled(format!("{ok_glyph} "), ctx.theme.tool.ok));
            spans.push(Span::styled(name, ctx.theme.chrome.muted));
        }
        TaskState::Cancelled => {
            spans.push(Span::styled(
                format!("{error_glyph} "),
                ctx.theme.chrome.muted,
            ));
            spans.push(Span::styled(name, ctx.theme.chrome.muted));
        }
        TaskState::Failed(_) => {
            spans.push(Span::styled(
                format!("{error_glyph} "),
                ctx.theme.tool.error,
            ));
            spans.push(Span::styled(name, ctx.theme.tool.error));
        }
    }

    for &segment in &config.tasks.segments {
        match segment {
            TaskStripSegment::Model => {
                if let Some(model) = task.model() {
                    let model = crate::sanitize_body_line(model);
                    spans.push(Span::styled(format!(" ({model})"), ctx.theme.chrome.muted));
                }
            }
            TaskStripSegment::Elapsed => {
                spans.push(Span::styled(
                    format!(" {elapsed_text}"),
                    ctx.theme.chrome.muted,
                ));
            }
            TaskStripSegment::Summary => {
                if let Some(detail) = summary
                    && summary_budget >= 4
                {
                    let fitted = truncate_to_width(detail, summary_budget - 2, ascii);
                    spans.push(Span::styled(format!(": {fitted}"), ctx.theme.chrome.muted));
                }
            }
        }
    }

    match &task.state {
        TaskState::Waiting => {
            spans.push(Span::styled(" (waiting)", ctx.theme.chrome.muted));
        }
        TaskState::Cancelled => {
            spans.push(Span::styled(" (cancelled)", ctx.theme.chrome.muted));
        }
        TaskState::Running(_) | TaskState::Completed | TaskState::Failed(_) => {}
    }

    if selected {
        for span in &mut spans {
            span.style = ctx.theme.overlay.selected;
        }
    }
    spans
}

fn build_finished_group_spans(
    prefix: &str,
    expanded: bool,
    counts: FinishedTaskCounts,
    ctx: RenderCtx<'_>,
    selected: bool,
    ascii: bool,
) -> Vec<Span<'static>> {
    let muted = ctx.theme.chrome.muted;
    let chevron = match (ascii, expanded) {
        (true, true) => "v",
        (true, false) => ">",
        (false, true) => "▾",
        (false, false) => "▸",
    };
    let mut spans = vec![
        Span::styled(prefix.to_owned(), muted),
        Span::styled(format!("{chevron} "), muted),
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

    if counts.completed > 0 {
        push_part(format!("{} completed", counts.completed), muted);
    }
    if counts.failed > 0 {
        push_part(format!("{} failed", counts.failed), ctx.theme.tool.error);
    }
    if counts.cancelled > 0 {
        push_part(format!("{} cancelled", counts.cancelled), muted);
    }

    if selected {
        for span in &mut spans {
            span.style = ctx.theme.overlay.selected;
        }
    }
    spans
}

fn build_task_strip_footer_line(
    focused: bool,
    selected_item: Option<TaskStripItem>,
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
    let group_items;
    let task_items;
    let items: &[HintItem<'_>] =
        if let Some(TaskStripItem::FinishedGroup { expanded, .. }) = selected_item {
            let enter_hint = if expanded {
                "Enter collapse"
            } else {
                "Enter expand"
            };
            group_items = [
                HintItem::new(&select_hint, 2),
                HintItem::new(enter_hint, 0),
                HintItem::new("x dismiss all", 3),
                HintItem::new("Esc back", 1),
            ];
            &group_items
        } else {
            task_items = [
                HintItem::new(&select_hint, 2),
                HintItem::new("Enter open", 0),
                HintItem::new("k cancel", 3),
                HintItem::new("x dismiss", 4),
                HintItem::new("Esc back", 1),
            ];
            &task_items
        };
    if hidden_below > 0 {
        let prefix = format!("  {down_arrow} {hidden_below} more");
        fit_hint_bar(Some((&prefix, muted)), items, muted, width, ascii)
    } else if width <= 2 {
        Line::default()
    } else {
        let inner = fit_hint_bar(None, items, muted, width - 2, ascii);
        let mut spans = Vec::with_capacity(inner.spans.len() + 1);
        spans.push(Span::styled("  ", muted));
        spans.extend(inner.spans);
        Line::from(spans)
    }
}
