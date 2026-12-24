//! Fullscreen entry viewer for inspecting complete transcript entries.

use ox_core::message::{BackgroundNotification, SubagentNotificationStatus};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::disclosure::{ENTRY_VIEWER_MAX_LINES, push_capped_lines};
use super::hint_bar::{HintItem, nav_vertical_key, render_interactive_hint_bar};
use super::primitives::{
    ScrollSummary, render_divider, render_footer_with_scroll, render_fullscreen_notice_footer,
    render_scrolled_lines, render_split_header, split_fullscreen_content,
};
use super::tool_call::{
    GutterCtx, ToolCallView, push_gutter_line, render_tool_call_full, sanitize_body_line,
    tool_call_title_target,
};
use super::transcript::{
    background_notification_subheader, format_archive_pointer_hint, notification_group_label,
    notification_is_cancelled, notification_is_failed, notification_label, task_notification_lines,
};
use crate::app::{
    App, CachedEntryViewerLines, EntryViewerCacheKey, EntryViewerState, ToolCallStatus,
    TranscriptEntry,
};
use crate::render::hit_map::{EntryViewerFooterAction, HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{WrapOptions, wrap_owned_line};
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme};

#[derive(Clone, Copy)]
pub(super) struct EntryViewerRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) state: &'a EntryViewerState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
}

pub(super) fn render_entry_viewer(
    view: EntryViewerRenderCtx<'_>,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let ascii = view.config.glyphs.is_ascii();
    let (header_area, top_divider, body_area, bottom_divider) =
        split_fullscreen_content(content_area);

    ensure_cached_lines(view.state, body_area.width, view.render.theme, ascii);
    let total_rows = view
        .state
        .cache
        .borrow()
        .as_ref()
        .map_or(0, |cached| cached.lines.len());

    render_header(view, total_rows, ascii, frame, header_area);
    if let Some(area) = top_divider {
        render_divider(view.render.theme.chrome.border, ascii, None, frame, area);
    }
    hits.push_selectable(body_area);
    let scroll_summary = render_body(view.state, frame, body_area);
    if let Some(area) = bottom_divider {
        render_divider(view.render.theme.chrome.border, ascii, None, frame, area);
    }
    render_footer(view, scroll_summary, ascii, frame, footer_area, hits);
}

fn ensure_cached_lines(state: &EntryViewerState, width: u16, theme: &Theme, ascii: bool) {
    let hit = state.cache.borrow().as_ref().is_some_and(|cached| {
        cached.key.width == width && cached.key.ascii == ascii && cached.key.theme == *theme
    });
    if hit {
        return;
    }

    let lines = build_entry_viewer_lines(&state.entry, width, theme, ascii);
    *state.cache.borrow_mut() = Some(Box::new(CachedEntryViewerLines {
        key: EntryViewerCacheKey {
            width,
            theme: theme.clone(),
            ascii,
        },
        lines,
    }));
}

pub(crate) fn build_entry_viewer_lines(
    entry: &TranscriptEntry,
    width: u16,
    theme: &Theme,
    ascii: bool,
) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    match entry {
        TranscriptEntry::ToolCall {
            name,
            arguments,
            summary,
            status,
            display,
            started_at,
            duration,
            ..
        } => {
            let view = ToolCallView {
                name,
                arguments,
                summary: summary.as_deref(),
                status,
                display: display.as_ref(),
                started_at: *started_at,
                duration: *duration,
            };
            render_tool_call_full(&mut out, view, theme, width, ascii, ENTRY_VIEWER_MAX_LINES);
        }

        TranscriptEntry::Shell { output, .. } => {
            if output.is_empty() {
                out.push(Line::from(Span::styled("(no output)", theme.chrome.muted)));
            } else {
                push_capped_raw_lines(
                    &mut out,
                    output.lines(),
                    theme.tool.body,
                    theme,
                    width,
                    ascii,
                );
            }
        }

        TranscriptEntry::Thinking(text) => {
            let trimmed = text.trim_end();
            if trimmed.is_empty() {
                out.push(Line::from(Span::styled("(empty)", theme.chrome.muted)));
            } else {
                push_capped_raw_lines(
                    &mut out,
                    trimmed.split('\n'),
                    theme.message.thinking_body,
                    theme,
                    width,
                    ascii,
                );
            }
        }

        TranscriptEntry::CompactionSummary {
            summary,
            archived_session_id,
            archived_seq_range,
        } => {
            push_compaction_summary_viewer_lines(
                &mut out,
                summary,
                archived_session_id.as_deref(),
                *archived_seq_range,
                theme,
                width,
                ascii,
            );
        }

        TranscriptEntry::BackgroundNotification { notifications } => {
            push_background_notification_viewer_lines(&mut out, notifications, theme, width, ascii);
        }

        TranscriptEntry::Assistant(text)
        | TranscriptEntry::Markdown(text)
        | TranscriptEntry::Recap { content: text } => {
            push_non_empty_markdown(&mut out, text.trim(), theme, width, ascii);
        }

        TranscriptEntry::User(text) => {
            push_capped_raw_lines(
                &mut out,
                text.split('\n'),
                theme.message.user_body,
                theme,
                width,
                ascii,
            );
        }

        TranscriptEntry::System(text) => {
            push_capped_raw_lines(
                &mut out,
                text.split('\n'),
                theme.message.system,
                theme,
                width,
                ascii,
            );
        }
    }

    out
}

fn push_capped_raw_lines<'a>(
    out: &mut Vec<Line<'static>>,
    lines: impl Iterator<Item = &'a str>,
    style: Style,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let gutter_ctx = GutterCtx::plain(theme, width, ascii);
    push_capped_lines(
        out,
        lines,
        ENTRY_VIEWER_MAX_LINES,
        theme,
        width,
        ascii,
        |dst, raw_line| {
            let clean = sanitize_body_line(raw_line);
            push_gutter_line(
                dst,
                Line::from(Span::styled(clean.into_owned(), style)),
                &gutter_ctx,
            );
        },
    );
}

fn push_compaction_summary_viewer_lines(
    out: &mut Vec<Line<'static>>,
    summary: &str,
    archived_session_id: Option<&str>,
    archived_seq_range: Option<(i64, i64)>,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let trimmed = summary.trim();
    if !trimmed.is_empty() {
        push_capped_markdown(out, trimmed, theme, width, ascii);
    }
    if let Some(session_id) = archived_session_id
        && out.len() < ENTRY_VIEWER_MAX_LINES
    {
        let hint = format_archive_pointer_hint(session_id, archived_seq_range);
        let gutter_ctx = GutterCtx::plain(theme, width, ascii);
        push_gutter_line(
            out,
            Line::from(Span::styled(hint, theme.chrome.muted)),
            &gutter_ctx,
        );
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled("(empty)", theme.chrome.muted)));
    }
}

fn push_background_notification_viewer_lines(
    out: &mut Vec<Line<'static>>,
    notifications: &[BackgroundNotification],
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let is_batched = notifications.len() > 1;
    let gutter_ctx = GutterCtx::plain(theme, width, ascii);
    for (idx, item) in notifications.iter().enumerate() {
        if out.len() >= ENTRY_VIEWER_MAX_LINES {
            break;
        }
        if idx > 0 {
            out.push(Line::default());
        }
        if is_batched {
            push_gutter_line(
                out,
                background_notification_subheader(item, theme),
                &gutter_ctx,
            );
        }

        match item {
            BackgroundNotification::Subagent(subagent) => match subagent.status {
                SubagentNotificationStatus::Completed => {
                    let trimmed = subagent.detail.trim();
                    if trimmed.is_empty() {
                        out.push(Line::from(Span::styled(
                            "(no text output)",
                            theme.chrome.muted,
                        )));
                    } else {
                        push_capped_markdown(out, trimmed, theme, width, ascii);
                    }
                }
                SubagentNotificationStatus::Failed => {
                    let text = if subagent.detail.trim().is_empty() {
                        subagent.summary.as_str()
                    } else {
                        subagent.detail.as_str()
                    };
                    if text.trim().is_empty() {
                        out.push(Line::from(Span::styled(
                            "(no error detail)",
                            theme.chrome.muted,
                        )));
                    } else {
                        push_capped_raw_lines(
                            out,
                            text.lines(),
                            theme.tool.error,
                            theme,
                            width,
                            ascii,
                        );
                    }
                }
            },
            BackgroundNotification::Task(task) => push_capped_lines(
                out,
                task_notification_lines(task, theme),
                ENTRY_VIEWER_MAX_LINES,
                theme,
                width,
                ascii,
                |dst, line| push_gutter_line(dst, line, &gutter_ctx),
            ),
        }
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled("(empty)", theme.chrome.muted)));
    }
}

fn push_non_empty_markdown(
    out: &mut Vec<Line<'static>>,
    trimmed: &str,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    if trimmed.is_empty() {
        out.push(Line::from(Span::styled("(empty)", theme.chrome.muted)));
    } else {
        push_capped_markdown(out, trimmed, theme, width, ascii);
    }
}

fn push_capped_markdown(
    out: &mut Vec<Line<'static>>,
    text: &str,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let md_opts = MarkdownOptions::new(theme).width(Some(width)).ascii(ascii);
    let rendered = render_markdown(text, &md_opts);
    let options = WrapOptions::new(usize::from(width)).hanging_indent(true);
    push_capped_lines(
        out,
        rendered.into_iter(),
        ENTRY_VIEWER_MAX_LINES,
        theme,
        width,
        ascii,
        |dst, line| dst.extend(wrap_owned_line(line, &options)),
    );
}

fn render_header(
    view: EntryViewerRenderCtx<'_>,
    total_rows: usize,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let noun = crate::pluralize(total_rows, "line", "lines");
    let count_label = format!("{total_rows} {noun}");
    let title = format_entry_title(&view.state.entry, view.config);
    render_split_header(
        &title,
        view.render.theme.overlay.title,
        Some(&count_label),
        view.render.theme.chrome.muted,
        ascii,
        frame,
        area,
    );
}

fn format_entry_title(entry: &TranscriptEntry, config: &TuiConfig) -> String {
    match entry {
        TranscriptEntry::ToolCall {
            name,
            arguments,
            summary,
            status,
            display,
            started_at,
            duration,
            ..
        } => {
            let icon = match status {
                ToolCallStatus::Running(_) => config.glyphs.tool_running_frame(0),
                ToolCallStatus::Ok(_) => config.glyphs.tool_ok.as_str(),
                ToolCallStatus::Error(_) => config.glyphs.tool_error.as_str(),
            };
            let view = ToolCallView {
                name,
                arguments,
                summary: summary.as_deref(),
                status,
                display: display.as_ref(),
                started_at: *started_at,
                duration: *duration,
            };
            let clean_name = sanitize_body_line(name);
            match tool_call_title_target(view) {
                Some(target) => format!("{icon} {clean_name}  {target}"),
                None => format!("{icon} {clean_name}"),
            }
        }
        TranscriptEntry::Thinking(_) => "Thinking".to_owned(),
        TranscriptEntry::Shell {
            command, exit_code, ..
        } => {
            let clean_cmd = sanitize_body_line(command);
            let exit = exit_code.map_or_else(|| "err".to_owned(), |c| format!("exit {c}"));
            format!("!{clean_cmd} ({exit})")
        }
        TranscriptEntry::CompactionSummary {
            archived_seq_range, ..
        } => match archived_seq_range {
            Some((start, end)) => format!("Compaction summary (seq {start}..={end})"),
            None => "Compaction summary".to_owned(),
        },
        TranscriptEntry::BackgroundNotification { notifications } => {
            format_background_notification_title(notifications, config)
        }
        TranscriptEntry::User(_) => "User message".to_owned(),
        TranscriptEntry::Assistant(_) => "Assistant message".to_owned(),
        TranscriptEntry::System(_) => "System message".to_owned(),
        TranscriptEntry::Markdown(_) => "Markdown".to_owned(),
        TranscriptEntry::Recap { .. } => "Session recap".to_owned(),
    }
}

fn format_background_notification_title(
    notifications: &[BackgroundNotification],
    config: &TuiConfig,
) -> String {
    let icon = if notifications.iter().any(notification_is_failed)
        || !notifications.is_empty() && notifications.iter().all(notification_is_cancelled)
    {
        config.glyphs.tool_error.as_str()
    } else {
        config.glyphs.tool_ok.as_str()
    };
    let label = match notifications {
        [single] => notification_label(single),
        many => {
            let group = notification_group_label(many);
            let count = many.len();
            format!("{group} ({count})")
        }
    };
    format!("{icon} {label}")
}

fn render_body(state: &EntryViewerState, frame: &mut Frame, area: Rect) -> Option<ScrollSummary> {
    let cached = state.cache.borrow();
    let lines: &[Line<'static>] = cached.as_ref().map_or(&[], |entry| entry.lines.as_slice());
    render_scrolled_lines(lines, &state.scroll, frame, area)
}

fn render_footer(
    view: EntryViewerRenderCtx<'_>,
    scroll_summary: Option<ScrollSummary>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    render_footer_with_scroll(
        scroll_summary,
        view.render.theme.chrome.muted,
        frame,
        area,
        |frame, hint_area| {
            if let Some(notice) = view.app.fullscreen_notice() {
                render_fullscreen_notice_footer(notice, view.render, view.config, frame, hint_area);
            } else {
                let nav = nav_vertical_key(ascii);
                let scroll_hint = format!("{nav} scroll");
                let items = [
                    (HintItem::new(&scroll_hint, 2), None),
                    (HintItem::new("PgUp/PgDn page", 4), None),
                    (HintItem::new("Home/End top/end", 3), None),
                    (
                        HintItem::new("c copy", 1),
                        Some(HitTarget::EntryViewerAction(EntryViewerFooterAction::Copy)),
                    ),
                    (
                        HintItem::new("q/Esc close", 0),
                        Some(HitTarget::EntryViewerAction(EntryViewerFooterAction::Close)),
                    ),
                ];
                render_interactive_hint_bar(
                    None,
                    &items,
                    view.render.theme.chrome.muted,
                    ascii,
                    frame,
                    hint_area,
                    hits,
                );
            }
        },
    );
}
