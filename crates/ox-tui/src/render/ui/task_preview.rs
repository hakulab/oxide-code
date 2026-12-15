//! Fullscreen live output preview for background subagents, teammates, and plugin tasks.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::hint_bar::{HintItem, hint_separator, render_interactive_hint_bar};
use super::transcript::{EntriesView, render_entries};
use super::{render_divider, split_fullscreen_content};
use crate::app::{
    App, BackgroundTaskRecord, TaskKind, TaskPreviewState, TaskState, format_elapsed_compact,
};
use crate::render::hit_map::{HitMap, HitTarget, TaskPreviewFooterAction};
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

#[derive(Clone, Copy)]
pub(super) struct TaskPreviewRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) state: &'a TaskPreviewState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
}

impl TaskPreviewRenderCtx<'_> {
    fn ascii(self) -> bool {
        self.config.glyphs.is_ascii()
    }
}

/// Renders [`crate::app::FullscreenMode::TaskPreview`] into `content_area` and `footer_area`.
pub(super) fn render_task_preview(
    view: TaskPreviewRenderCtx<'_>,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let ascii = view.ascii();
    let (header_area, top_divider, body_area, bottom_divider) =
        split_fullscreen_content(content_area);

    let total = view.app.background_tasks().len();
    let Some((index, record)) = view.app.task_preview_record(view.state) else {
        let line = Line::from(Span::styled(
            truncate_to_width(
                "No active task selected.",
                usize::from(header_area.width),
                ascii,
            ),
            view.render.theme.chrome.muted,
        ));
        frame.render_widget(Paragraph::new(line), header_area);
        render_footer(view, None, total, frame, footer_area, hits);
        return;
    };

    render_header(view, record, index, total, frame, header_area);
    if let Some(area) = top_divider {
        render_divider(frame, area, view.render.theme.chrome.border, ascii, None);
    }
    render_body(view, record, frame, body_area, hits);
    if let Some(area) = bottom_divider {
        render_divider(frame, area, view.render.theme.chrome.border, ascii, None);
    }
    render_footer(view, Some(record), total, frame, footer_area, hits);
}

fn render_header(
    view: TaskPreviewRenderCtx<'_>,
    record: &BackgroundTaskRecord,
    index: usize,
    total: usize,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let ascii = view.ascii();

    let counter = (total > 1).then(|| format!("[{}/{total}]", index + 1));
    let (left_area, right_area) = match counter.as_deref() {
        Some(label) if label.width() + 2 < width => {
            let right_w = u16::try_from(label.width()).unwrap_or(area.width);
            let [left, _, right] = Layout::horizontal([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(right_w),
            ])
            .areas(area);
            (left, Some((right, label)))
        }
        _ => (area, None),
    };

    let sep = hint_separator(ascii);
    let mut parts = vec![record.name.clone()];
    match &record.kind {
        TaskKind::Subagent {
            profile,
            model,
            turns,
            ..
        } => {
            if let Some(profile) = profile.as_deref().filter(|p| !p.is_empty()) {
                parts.push(profile.to_owned());
            }
            if !model.is_empty() {
                parts.push(model.clone());
            }
            parts.push(format_state_label(&record.state, view.config));
            let turn_word = if *turns == 1 { "turn" } else { "turns" };
            parts.push(format!("{turns} {turn_word}"));
        }

        TaskKind::PluginTask {
            kind, exit_code, ..
        } => {
            if !kind.is_empty() && kind != &record.name {
                parts.push(kind.clone());
            }
            parts.push(format_state_label(&record.state, view.config));
            if let Some(code) = exit_code {
                parts.push(format!("exit {code}"));
            }
        }
    }
    parts.push(format_elapsed_compact(record.elapsed_now()));

    let header_text = parts.join(sep);
    let fitted = truncate_to_width(&header_text, usize::from(left_area.width), ascii);
    let state_style = match record.state {
        TaskState::Running(_) => view.render.theme.overlay.title,
        TaskState::Completed => view.render.theme.tool.ok,
        TaskState::Failed(_) => view.render.theme.tool.error,
        TaskState::Waiting | TaskState::Cancelled => view.render.theme.chrome.muted,
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(fitted, state_style))),
        left_area,
    );

    if let Some((right, label)) = right_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                label,
                view.render.theme.chrome.muted,
            )))
            .alignment(Alignment::Right),
            right,
        );
    }
}

fn render_body(
    view: TaskPreviewRenderCtx<'_>,
    record: &BackgroundTaskRecord,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        view.state.viewport_height.set(0);
        return;
    }
    let ascii = view.ascii();

    let transcript_area = if !record.description.is_empty() && area.height >= 3 {
        let [desc_area, rest] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
        let fitted = truncate_to_width(&record.description, usize::from(desc_area.width), ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                fitted,
                view.render.theme.chrome.muted,
            ))),
            desc_area,
        );
        rest
    } else {
        area
    };

    if record.entries.is_empty() {
        hits.push(transcript_area, HitTarget::TaskPreviewBodyPane);
        view.state.viewport_height.set(transcript_area.height);
        view.state.scroll.set(0);
        let placeholder = if record.is_active() {
            "Waiting for output..."
        } else {
            "No output captured."
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(placeholder, usize::from(transcript_area.width), ascii),
                view.render.theme.chrome.muted,
            ))),
            transcript_area,
        );
        return;
    }

    let max_scroll = render_entries(
        EntriesView {
            entries: &record.entries,
            hidden_turns: 0,
            scroll: view.state.scroll.get(),
            viewport_height: &view.state.viewport_height,
            markdown_caches: view.app.task_preview_markdown_caches(),
            spinner_tick: view.app.spinner_tick(),
            pane_target: HitTarget::TaskPreviewBodyPane,
        },
        RenderCtx {
            expanded: view.state.expanded,
            ..view.render
        },
        view.config,
        frame,
        transcript_area,
        hits,
    );
    view.state
        .scroll
        .set(view.state.scroll.get().min(max_scroll));
}

fn render_footer(
    view: TaskPreviewRenderCtx<'_>,
    record: Option<&BackgroundTaskRecord>,
    total: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let ascii = view.ascii();

    if let Some(draft) = &view.state.message_draft {
        let recipient = record.map_or("agent", |r| r.name.as_str());
        render_message_draft_footer(view, recipient, draft, ascii, frame, area);
        return;
    }

    if let Some(notice) = &view.state.notice {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(notice, width, ascii),
                view.render.theme.overlay.selected,
            ))),
            area,
        );
        return;
    }

    let is_active = record.is_some_and(BackgroundTaskRecord::is_active);
    let can_message = record.is_some_and(|r| r.is_active() && r.is_subagent());
    let expand_label = if view.state.expanded {
        "Ctrl+O collapse"
    } else {
        "Ctrl+O expand"
    };
    let switch_label = if ascii {
        "<-/-> switch"
    } else {
        "←/→ switch"
    };
    let scroll_label = if ascii {
        "Up/Dn scroll"
    } else {
        "↑/↓ scroll"
    };

    let mut items = Vec::with_capacity(6);
    if total > 1 {
        items.push((
            HintItem::new(switch_label, 1),
            Some(HitTarget::TaskPreviewAction(
                TaskPreviewFooterAction::SwitchNext,
            )),
        ));
    }
    items.push((HintItem::new(scroll_label, 4), None));
    items.push((
        HintItem::new(expand_label, 3),
        Some(HitTarget::TaskPreviewAction(
            TaskPreviewFooterAction::ToggleExpand,
        )),
    ));
    if can_message {
        items.push((
            HintItem::new("m message", 2),
            Some(HitTarget::TaskPreviewAction(
                TaskPreviewFooterAction::Message,
            )),
        ));
    }
    if is_active {
        items.push((
            HintItem::new("k kill", 2),
            Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::Kill)),
        ));
    }
    items.push((
        HintItem::new("Esc close", 0),
        Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::Close)),
    ));

    render_interactive_hint_bar(
        None,
        &items,
        view.render.theme.chrome.muted,
        ascii,
        frame,
        area,
        hits,
    );
}

fn render_message_draft_footer(
    view: TaskPreviewRenderCtx<'_>,
    recipient: &str,
    draft: &str,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    let prefix = format!("Message {recipient}: ");
    let draft_text = format!("{draft}_");
    let sep = hint_separator(ascii);
    let suffix = format!("  (Enter send{sep}Esc cancel)");
    let full_w = prefix.width() + draft_text.width() + suffix.width();
    let line = if full_w <= width {
        Line::from(vec![
            Span::styled(prefix, view.render.theme.overlay.title),
            Span::styled(draft_text, view.render.theme.overlay.selected),
            Span::styled(suffix, view.render.theme.chrome.muted),
        ])
    } else if prefix.width() < width {
        let rem = width - prefix.width();
        Line::from(vec![
            Span::styled(prefix, view.render.theme.overlay.title),
            Span::styled(
                tail_to_width(&draft_text, rem),
                view.render.theme.overlay.selected,
            ),
        ])
    } else {
        Line::from(Span::styled(
            truncate_to_width(&prefix, width, ascii),
            view.render.theme.overlay.title,
        ))
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn tail_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut used = 0usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let ch_w = ch.width().unwrap_or(0);
        if used + ch_w > max_width {
            break;
        }
        used += ch_w;
        start = idx;
    }
    text[start..].to_owned()
}

fn format_state_label(state: &TaskState, config: &TuiConfig) -> String {
    match state {
        TaskState::Running(activity) if activity.is_empty() => "running".to_owned(),
        TaskState::Running(activity) => format!("running ({activity})"),
        TaskState::Waiting => "waiting".to_owned(),
        TaskState::Completed => format!("{} completed", config.glyphs.tool_ok),
        TaskState::Cancelled => "cancelled".to_owned(),
        TaskState::Failed(err) if err.is_empty() => {
            format!("{} failed", config.glyphs.tool_error)
        }
        TaskState::Failed(err) => format!("{} failed: {err}", config.glyphs.tool_error),
    }
}
