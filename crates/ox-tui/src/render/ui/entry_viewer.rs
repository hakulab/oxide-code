//! Fullscreen Tier 2 viewer for inspecting full transcript entries.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::disclosure::{ENTRY_VIEWER_MAX_LINES, push_viewer_cap_notice};
use super::hint_bar::{HintItem, render_interactive_hint_bar};
use super::primitives::{
    render_divider, render_fullscreen_notice_footer, split_fullscreen_content,
};
use super::tool_call::{
    GutterCtx, ToolCallView, push_gutter_line, render_tool_call_full, sanitize_body_line,
    tool_call_title_target,
};
use super::transcript::format_archive_pointer_hint;
use crate::app::{
    App, CachedEntryViewerLines, EntryViewerCacheKey, EntryViewerState, ToolCallStatus,
    TranscriptEntry,
};
use crate::render::hit_map::{EntryViewerFooterAction, HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_owned_line};
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme};

#[derive(Clone, Copy)]
pub(super) struct EntryViewerRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) state: &'a EntryViewerState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
}

#[derive(Clone, Copy)]
struct ScrollSummary {
    first_row: usize,
    last_row: usize,
    total_rows: usize,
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

fn render_header(
    view: EntryViewerRenderCtx<'_>,
    total_rows: usize,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }

    let noun = crate::pluralize(total_rows, "line", "lines");
    let count_label = format!("{total_rows} {noun}");
    let count_w = count_label.width();

    let (left_area, right_area) = if count_w + 2 < width {
        let right_w = u16::try_from(count_w).unwrap_or(area.width);
        let [left, _, right] = Layout::horizontal([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(right_w),
        ])
        .areas(area);
        (left, Some(right))
    } else {
        (area, None)
    };

    let title = format_entry_title(&view.state.entry, view.config);
    let fitted = truncate_to_width(&title, usize::from(left_area.width), ascii);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            fitted,
            view.render.theme.overlay.title,
        ))),
        left_area,
    );

    if let Some(right) = right_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                count_label,
                view.render.theme.chrome.muted,
            )))
            .alignment(Alignment::Right),
            right,
        );
    }
}

fn render_body(state: &EntryViewerState, frame: &mut Frame, area: Rect) -> Option<ScrollSummary> {
    if area.width == 0 || area.height == 0 {
        _ = state.scroll.record_viewport(0, 0);
        return None;
    }

    let cached = state.cache.borrow();
    let lines: &[Line<'static>] = cached.as_ref().map_or(&[], |entry| entry.lines.as_slice());
    let total_rows = lines.len();
    let viewport_rows = usize::from(area.height);
    let max_scroll = u16::try_from(total_rows.saturating_sub(viewport_rows)).unwrap_or(u16::MAX);
    let effective_scroll = usize::from(state.scroll.record_viewport(area.height, max_scroll));
    let end = effective_scroll
        .saturating_add(viewport_rows)
        .min(total_rows);
    let visible: Vec<Line<'static>> = lines[effective_scroll..end].to_vec();
    frame.render_widget(Paragraph::new(visible), area);

    (total_rows > viewport_rows).then_some(ScrollSummary {
        first_row: effective_scroll + 1,
        last_row: end,
        total_rows,
    })
}

fn render_footer(
    view: EntryViewerRenderCtx<'_>,
    scroll_summary: Option<ScrollSummary>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let scroll_text =
        scroll_summary.map(|s| format!("{}-{} / {}", s.first_row, s.last_row, s.total_rows));
    let scroll_w = scroll_text.as_deref().map_or(0, str::width);

    let (hint_area, scroll_area) = if let Some(ref text) = scroll_text
        && usize::from(area.width) > scroll_w + 12
    {
        let sw = u16::try_from(scroll_w).unwrap_or(0);
        let [left, _, right] = Layout::horizontal([
            Constraint::Min(1),
            Constraint::Length(2),
            Constraint::Length(sw),
        ])
        .areas(area);
        (left, Some((right, text.as_str())))
    } else {
        (area, None)
    };

    if let Some(notice) = view.app.fullscreen_notice() {
        render_fullscreen_notice_footer(notice, view.render, view.config, frame, hint_area);
    } else {
        let items = [
            (HintItem::new("j/k scroll", 2), None),
            (HintItem::new("PgUp/PgDn page", 4), None),
            (HintItem::new("g/G top/end", 3), None),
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

    if let Some((right_rect, text)) = scroll_area {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text.to_owned(),
                view.render.theme.chrome.muted,
            )))
            .alignment(Alignment::Right),
            right_rect,
        );
    }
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
        TranscriptEntry::User(_) => "User message".to_owned(),
        TranscriptEntry::Assistant(_) => "Assistant message".to_owned(),
        TranscriptEntry::System(_) => "System message".to_owned(),
        TranscriptEntry::Markdown(_) => "Markdown".to_owned(),
        TranscriptEntry::Recap { .. } => "Session recap".to_owned(),
    }
}

fn build_entry_viewer_lines(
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

fn push_capped_raw_lines<'a>(
    out: &mut Vec<Line<'static>>,
    mut lines: impl Iterator<Item = &'a str>,
    style: Style,
    theme: &Theme,
    width: u16,
    ascii: bool,
) {
    let gutter_ctx = GutterCtx::plain(theme, width, ascii);
    let mut remaining_raw = 0usize;
    for raw_line in lines.by_ref() {
        if out.len() >= ENTRY_VIEWER_MAX_LINES {
            remaining_raw = 1 + lines.count();
            break;
        }
        let clean = sanitize_body_line(raw_line);
        push_gutter_line(
            out,
            Line::from(Span::styled(clean.into_owned(), style)),
            &gutter_ctx,
        );
    }
    let wrapped_overflow = out.len().saturating_sub(ENTRY_VIEWER_MAX_LINES);
    let total_remaining = remaining_raw.saturating_add(wrapped_overflow);
    if total_remaining > 0 {
        out.truncate(ENTRY_VIEWER_MAX_LINES);
        push_viewer_cap_notice(out, total_remaining, theme, width, ascii);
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
    let mut iter = rendered.into_iter();
    let mut remaining = 0usize;
    for line in iter.by_ref() {
        if out.len() >= ENTRY_VIEWER_MAX_LINES {
            remaining = 1 + iter.count();
            break;
        }
        out.extend(wrap_owned_line(line, &options));
    }
    let wrapped_overflow = out.len().saturating_sub(ENTRY_VIEWER_MAX_LINES);
    let total_remaining = remaining.saturating_add(wrapped_overflow);
    if total_remaining > 0 {
        out.truncate(ENTRY_VIEWER_MAX_LINES);
        push_viewer_cap_notice(out, total_remaining, theme, width, ascii);
    }
}
