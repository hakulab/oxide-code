//! Fullscreen live output preview for background subagents, teammates, and plugin tasks.

use std::borrow::Cow;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::hint_bar::{
    HintItem, hint_separator, nav_horizontal_key, nav_vertical_key, render_interactive_hint_bar,
};
use super::primitives::{
    InlineDraftFooter, render_divider, render_fullscreen_notice_footer, render_inline_draft_footer,
    render_notice_footer_message, render_split_header, split_fullscreen_content,
};
use super::transcript::{EntriesView, render_entries};
use crate::app::{
    App, BackgroundTaskRecord, TaskKind, TaskPreviewState, TaskState, format_elapsed_compact,
};
use crate::input::dismiss::DismissPolicy;
use crate::input::keymap::CommandId;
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

    let now = view.app.task_clock_now();
    render_header(view, record, index, total, now, frame, header_area);
    if let Some(area) = top_divider {
        render_divider(view.render.theme.chrome.border, ascii, None, frame, area);
    }
    render_body(view, record, frame, body_area, hits);
    if let Some(area) = bottom_divider {
        render_divider(view.render.theme.chrome.border, ascii, None, frame, area);
    }
    render_footer(view, Some(record), total, frame, footer_area, hits);
}

fn render_header(
    view: TaskPreviewRenderCtx<'_>,
    record: &BackgroundTaskRecord,
    index: usize,
    total: usize,
    now: Instant,
    frame: &mut Frame,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let ascii = view.ascii();
    let counter = (total > 1).then(|| format!("[{}/{total}]", index + 1));

    let sep = hint_separator(ascii);
    let clean_name = crate::sanitize_body_line(&record.name).into_owned();
    let mut parts = vec![clean_name.clone()];
    match &record.kind {
        TaskKind::Subagent {
            profile,
            model,
            turns,
            ..
        } => {
            if let Some(profile) = profile.as_deref() {
                let clean_profile = crate::sanitize_body_line(profile);
                if !clean_profile.is_empty() {
                    parts.push(clean_profile.into_owned());
                }
            }
            let clean_model = crate::sanitize_body_line(model);
            if !clean_model.is_empty() {
                parts.push(clean_model.into_owned());
            }
            parts.push(format_state_label(&record.state, view.config));
            let turn_word = crate::pluralize(*turns, "turn", "turns");
            parts.push(format!("{turns} {turn_word}"));
        }

        TaskKind::PluginTask {
            kind, exit_code, ..
        } => {
            let clean_kind = crate::sanitize_body_line(kind);
            if !clean_kind.is_empty() && clean_kind != clean_name {
                parts.push(clean_kind.into_owned());
            }
            parts.push(format_state_label(&record.state, view.config));
            if let Some(code) = exit_code {
                parts.push(format!("exit {code}"));
            }
        }
    }
    parts.push(format_elapsed_compact(record.elapsed(now)));

    let header_text = parts.join(sep);
    let state_style = match record.state {
        TaskState::Running(_) => view.render.theme.overlay.title,
        TaskState::Completed => view.render.theme.tool.ok,
        TaskState::Failed(_) => view.render.theme.tool.error,
        TaskState::Waiting | TaskState::Cancelled => view.render.theme.chrome.muted,
    };
    render_split_header(
        &header_text,
        state_style,
        counter.as_deref(),
        view.render.theme.chrome.muted,
        ascii,
        frame,
        area,
    );
}

fn render_body(
    view: TaskPreviewRenderCtx<'_>,
    record: &BackgroundTaskRecord,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        view.state.scroll.set_viewport_height(0);
        return;
    }
    let ascii = view.ascii();

    let clean_desc = crate::sanitize_body_line(&record.description);
    let transcript_area = if !clean_desc.is_empty() && area.height >= 3 {
        let [desc_area, rest] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
        let fitted = truncate_to_width(&clean_desc, usize::from(desc_area.width), ascii);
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
        hits.push_selectable(transcript_area);
        view.state
            .scroll
            .set_viewport_height(transcript_area.height);
        view.state.scroll.reset();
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

    render_entries(
        EntriesView {
            tracked: &record.entries,
            slice_start: 0,
            entry_offset: record.evicted_entries(),
            hidden_turns: 0,
            scroll: &view.state.scroll,
            transcript_view: view.state.expand.view(),
            expand_overrides: view.state.expand.overrides(),
            markdown_caches: view.app.task_preview_markdown_caches(),
            render_cache: view.app.task_preview_render_cache(),
            spinner_tick: view.app.spinner_tick(),
            surface: crate::app::CodeBlockSurface::TaskPreview,
            copied_block: view.app.copied_code_block(),
            pane_target: None,
            jump_pill_target: None,
            pause_auto_follow: view.app.is_selecting_text(),
            now: view.app.task_clock_now(),
        },
        RenderCtx {
            expanded: view.state.expand.default_expanded(),
            ..view.render
        },
        view.config,
        frame,
        transcript_area,
        hits,
    );
}

fn render_footer(
    view: TaskPreviewRenderCtx<'_>,
    record: Option<&BackgroundTaskRecord>,
    total: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let ascii = view.ascii();

    if let Some(draft) = &view.state.message_draft {
        let recipient = record.map_or(Cow::Borrowed("agent"), |r| {
            crate::sanitize_body_line(&r.name)
        });
        let prefix = format!("Message {recipient}: ");
        render_inline_draft_footer(
            InlineDraftFooter {
                prefix: &prefix,
                draft,
                cursor: view.state.message_cursor,
                submit_verb: "send",
            },
            view.render,
            ascii,
            frame,
            area,
        );
        return;
    }

    if let Some(notice) = &view.state.notice {
        render_notice_footer_message(
            notice.severity,
            &notice.message,
            view.render,
            view.config,
            frame,
            area,
        );
        return;
    }

    if let Some(notice) = view.app.fullscreen_notice() {
        render_fullscreen_notice_footer(notice, view.render, view.config, frame, area);
        return;
    }

    let is_active = record.is_some_and(BackgroundTaskRecord::is_active);
    let can_message = record.is_some_and(|r| r.is_active() && r.is_subagent());
    let expand_verb = if view.state.expand.default_expanded() {
        "collapse"
    } else {
        "expand"
    };
    let expand_label = view
        .app
        .keymap()
        .compact_label(CommandId::ToggleExpand)
        .map(|key| format!("{key} {expand_verb}"));
    let h_nav = nav_horizontal_key(ascii);
    let v_nav = nav_vertical_key(ascii);
    let switch_label = format!("{h_nav} switch");
    let scroll_label = format!("{v_nav} scroll");

    let mut items = Vec::with_capacity(6);
    if total > 1 {
        items.push((
            HintItem::new(&switch_label, 1),
            Some(HitTarget::TaskPreviewAction(
                TaskPreviewFooterAction::SwitchNext,
            )),
        ));
    }
    items.push((HintItem::new(&scroll_label, 4), None));
    if let Some(label) = expand_label.as_deref() {
        items.push((
            HintItem::new(label, 3),
            Some(HitTarget::TaskPreviewAction(
                TaskPreviewFooterAction::ToggleExpand,
            )),
        ));
    }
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
            HintItem::new("k cancel", 2),
            Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::Kill)),
        ));
    }
    let close_hint = DismissPolicy::EscOrQ.hint_label("close");
    items.push((
        HintItem::new(&close_hint, 0),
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

fn format_state_label(state: &TaskState, config: &TuiConfig) -> String {
    match state {
        TaskState::Running(activity) => {
            let clean = crate::sanitize_body_line(activity);
            if clean.is_empty() {
                "running".to_owned()
            } else {
                format!("running ({clean})")
            }
        }
        TaskState::Waiting => "waiting".to_owned(),
        TaskState::Completed => format!("{} completed", config.glyphs.tool_ok),
        TaskState::Cancelled => "cancelled".to_owned(),
        TaskState::Failed(err) => {
            let clean = crate::sanitize_body_line(err);
            if clean.is_empty() {
                format!("{} failed", config.glyphs.tool_error)
            } else {
                format!("{} failed: {clean}", config.glyphs.tool_error)
            }
        }
    }
}
