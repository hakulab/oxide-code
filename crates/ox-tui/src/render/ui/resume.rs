//! Fullscreen searchable `/resume` session picker rendering.

use ox_core::session::SessionSummary;
use ox_core::state::now_millis;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::{HintItem, hint_separator, render_interactive_hint_bar};
use super::transcript::render_preview_entries;
use super::{
    bordered_block, list_item_prefix, render_divider, search_icon_prefix, split_fullscreen_content,
    visible_window,
};
use crate::app::{App, ResumeState};
use crate::render::hit_map::{HitMap, HitTarget, ResumeFooterAction};
use crate::render::wrapping::{truncate_to_width, wrap_lines};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

/// Minimum terminal width for the 2-column list + preview split layout.
const WIDE_SPLIT_MIN_WIDTH: u16 = 100;

#[derive(Clone, Copy)]
pub(super) struct ResumeRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) state: &'a ResumeState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
}

/// Renders the fullscreen `/resume` session picker into `content_area` and `footer_area`.
pub(super) fn render_resume(
    view: ResumeRenderCtx<'_>,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let (search_area, top_divider, body_area, bottom_divider) =
        split_fullscreen_content(content_area);

    let filtered = view.state.filtered_sessions(view.app.cwd());
    let selected_idx = if filtered.is_empty() {
        0
    } else {
        view.state.selected.min(filtered.len() - 1)
    };
    let selected_session = filtered.get(selected_idx).copied();

    render_search_bar(view, filtered.len(), frame, search_area, hits);

    let junction_x = if body_area.width >= WIDE_SPLIT_MIN_WIDTH {
        let [list_area, preview_area] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(body_area);
        render_session_list(view, &filtered, selected_idx, frame, list_area, hits);
        render_preview_pane(view, selected_session, true, frame, preview_area, hits);
        Some(preview_area.x)
    } else if view.state.show_preview {
        render_preview_pane(view, selected_session, false, frame, body_area, hits);
        None
    } else {
        render_session_list(view, &filtered, selected_idx, frame, body_area, hits);
        None
    };

    let ascii = view.config.glyphs.is_ascii();
    if let Some(area) = top_divider {
        render_divider(
            frame,
            area,
            view.render.theme.chrome.border,
            ascii,
            junction_x.map(|x| (x, true)),
        );
    }
    if let Some(area) = bottom_divider {
        render_divider(
            frame,
            area,
            view.render.theme.chrome.border,
            ascii,
            junction_x.map(|x| (x, false)),
        );
    }

    render_resume_footer(view, body_area.width, frame, footer_area, hits);
}

fn render_search_bar(
    view: ResumeRenderCtx<'_>,
    shown: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner_width = usize::from(area.width);
    if inner_width == 0 {
        return;
    }

    let ascii = view.config.glyphs.is_ascii();
    let total = view.state.sessions.len();
    let scope_badge = if view.state.all_projects {
        "[All Projects]"
    } else {
        "[Current Folder]"
    };
    let count_text = format!(" ({shown}/{total})");
    let icon_prefix = search_icon_prefix(&view.config.glyphs.search);
    let icon_w = icon_prefix.width();
    if icon_w >= inner_width {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(&view.config.glyphs.search, inner_width, ascii),
                view.render.theme.overlay.title,
            ))),
            area,
        );
        return;
    }

    let is_empty = view.state.query.is_empty();
    let query_style = if is_empty {
        view.render.theme.chrome.muted
    } else {
        view.render.theme.overlay.title
    };
    let after_icon = inner_width - icon_w;
    let badge_and_count_w = 2 + scope_badge.width() + count_text.width();
    let full_query = if is_empty {
        "Search sessions by title, id, model, or path..."
    } else {
        view.state.query.as_str()
    };
    let query = if full_query.width() + badge_and_count_w <= after_icon {
        full_query
    } else if is_empty {
        "Search..."
    } else {
        view.state.query.as_str()
    };

    let mut spans = vec![Span::styled(icon_prefix, view.render.theme.overlay.title)];
    if badge_and_count_w + 4 <= after_icon {
        let fitted_query = truncate_to_width(query, after_icon - badge_and_count_w, ascii);
        hits.push_row_span(
            area,
            0,
            icon_w + fitted_query.width() + 2,
            scope_badge.width(),
            HitTarget::ResumeScopeToggle,
        );
        spans.push(Span::styled(fitted_query, query_style));
        spans.push(Span::styled("  ", view.render.theme.chrome.muted));
        spans.push(Span::styled(
            scope_badge,
            view.render.theme.overlay.selected,
        ));
        spans.push(Span::styled(count_text, view.render.theme.chrome.muted));
    } else if count_text.width() + 4 <= after_icon {
        spans.push(Span::styled(
            truncate_to_width(query, after_icon - count_text.width(), ascii),
            query_style,
        ));
        spans.push(Span::styled(count_text, view.render.theme.chrome.muted));
    } else {
        spans.push(Span::styled(
            truncate_to_width(query, after_icon, ascii),
            query_style,
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_session_list(
    view: ResumeRenderCtx<'_>,
    filtered: &[&SessionSummary],
    selected_idx: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::ResumeListPane);
    let inner_width = usize::from(area.width);
    let ascii = view.config.glyphs.is_ascii();
    let max_rows = (usize::from(area.height) / 2).max(1);
    view.state.list_page_size.set(max_rows);
    if filtered.is_empty() {
        let mut lines = vec![Line::from(Span::styled(
            truncate_to_width("No matching sessions.", inner_width, ascii),
            view.render.theme.chrome.muted,
        ))];
        if !view.state.all_projects {
            lines.push(Line::from(Span::styled(
                truncate_to_width("Press Tab to search all projects.", inner_width, ascii),
                view.render.theme.chrome.muted,
            )));
        }
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let range = visible_window(filtered.len(), selected_idx, max_rows);
    let now = now_millis();
    let sep = hint_separator(ascii);
    let gutter_width = search_icon_prefix(&view.config.glyphs.search).width();
    let meta_indent = list_item_prefix(false, gutter_width);
    let mut lines = Vec::with_capacity(range.len() * 2);

    for (offset, idx) in range.enumerate() {
        let session = filtered[idx];
        let is_selected = idx == selected_idx;

        lines.push(build_session_title_line(
            view,
            session,
            is_selected,
            gutter_width,
            inner_width,
        ));

        let age = format_relative_age(now, session.updated_at);
        let msg_word = if session.message_count == 1 {
            "msg"
        } else {
            "msgs"
        };
        let short_dir = shorten_path(&session.working_dir, ascii);
        let meta = format!(
            "{meta_indent}{age}{sep}{}{sep}{} {msg_word}{sep}{short_dir}",
            session.model, session.message_count
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&meta, inner_width, ascii),
            view.render.theme.chrome.muted,
        )));

        let row_y = area
            .y
            .saturating_add(u16::try_from(offset.saturating_mul(2)).unwrap_or(u16::MAX));
        let row_rect = Rect::new(area.x, row_y, area.width, 2).intersection(area);
        hits.push(row_rect, HitTarget::ResumeSessionRow(idx));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn build_session_title_line(
    view: ResumeRenderCtx<'_>,
    session: &SessionSummary,
    is_selected: bool,
    gutter_width: usize,
    inner_width: usize,
) -> Line<'static> {
    let ascii = view.config.glyphs.is_ascii();
    let is_current = view.app.session_id() == Some(session.id.as_str());
    let is_fork = session.parent_session_id.is_some();
    let title = if session.title.trim().is_empty() {
        "(untitled)"
    } else {
        session.title.as_str()
    };
    let marker = list_item_prefix(is_selected, gutter_width);
    let branch_prefix = if is_fork {
        if ascii { "`- " } else { "↳ " }
    } else {
        ""
    };
    let prefix = format!("{marker}{branch_prefix}");
    let prefix_w = prefix.width();
    let title_style = if is_selected {
        view.render.theme.overlay.selected
    } else {
        view.render.theme.overlay.title
    };

    let badges_width =
        usize::from(is_current) * " [current]".width() + usize::from(is_fork) * " [fork]".width();
    let mut row1 = Vec::new();
    let show_badges = if inner_width <= prefix_w {
        row1.push(Span::styled(
            truncate_to_width(&prefix, inner_width, ascii),
            title_style,
        ));
        false
    } else if prefix_w + title.width() + badges_width <= inner_width
        || prefix_w + badges_width + 4 <= inner_width
    {
        let title_budget = inner_width - prefix_w - badges_width;
        row1.push(Span::styled(prefix, title_style));
        row1.push(Span::styled(
            truncate_to_width(title, title_budget, ascii),
            title_style,
        ));
        true
    } else {
        row1.push(Span::styled(prefix, title_style));
        row1.push(Span::styled(
            truncate_to_width(title, inner_width - prefix_w, ascii),
            title_style,
        ));
        false
    };
    if show_badges {
        if is_current {
            row1.push(Span::styled(" [current]", view.render.theme.chrome.muted));
        }
        if is_fork {
            row1.push(Span::styled(" [fork]", view.render.theme.chrome.muted));
        }
    }
    Line::from(row1)
}

fn render_preview_pane(
    view: ResumeRenderCtx<'_>,
    selected: Option<&SessionSummary>,
    with_left_border: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::ResumePreviewPane);
    let inner = if with_left_border {
        let block = bordered_block(
            Borders::LEFT,
            false,
            view.render.theme.chrome.border,
            view.config.glyphs.is_ascii(),
            1,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };

    let Some(session) = selected else {
        view.state.preview_scroll.set(0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No session selected.",
                view.render.theme.chrome.muted,
            ))),
            inner,
        );
        return;
    };

    let title = if session.title.trim().is_empty() {
        "(untitled)"
    } else {
        session.title.as_str()
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(title.to_owned(), view.render.theme.overlay.title),
            Span::styled(
                format!("  ({})", session.id),
                view.render.theme.chrome.muted,
            ),
        ]),
        Line::default(),
    ];

    if view.state.preview_entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "No messages in this session yet.",
            view.render.theme.chrome.muted,
        )));
    } else {
        lines.extend(render_preview_entries(
            &view.state.preview_entries,
            view.render,
            view.config,
            inner.width,
        ));
    }

    let wrapped = wrap_lines(&lines, usize::from(inner.width));
    let max_scroll = wrapped.len().saturating_sub(usize::from(inner.height));
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped = view.state.preview_scroll.get().min(max_scroll_u16);
    view.state.preview_scroll.set(clamped);

    frame.render_widget(Paragraph::new(wrapped).scroll((clamped, 0)), inner);
}

fn render_resume_footer(
    view: ResumeRenderCtx<'_>,
    body_width: u16,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    let ascii = view.config.glyphs.is_ascii();

    if let Some(id) = &view.state.confirm_delete {
        render_resume_delete_prompt(view, id, frame, area, hits);
        return;
    }

    if let Some((_, draft)) = &view.state.renaming {
        let prefix = "Rename: ";
        let draft_text = format!("{draft}_");
        let sep = hint_separator(ascii);
        let suffix = format!("  (Enter save{sep}Esc cancel)");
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
                    truncate_to_width(&draft_text, rem, ascii),
                    view.render.theme.overlay.selected,
                ),
            ])
        } else {
            Line::from(Span::styled(
                truncate_to_width(prefix, width, ascii),
                view.render.theme.overlay.title,
            ))
        };
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    if let Some(notice) = &view.state.notice {
        let line = Line::from(Span::styled(
            truncate_to_width(notice, width, ascii),
            view.render.theme.overlay.selected,
        ));
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    let mut items = vec![
        (HintItem::new("↑/↓ select", 2), None),
        (
            HintItem::new("Tab scope", 3),
            Some(HitTarget::ResumeAction(ResumeFooterAction::ToggleScope)),
        ),
        (
            HintItem::new("Enter resume", 0),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Resume)),
        ),
    ];
    if body_width < WIDE_SPLIT_MIN_WIDTH {
        items.push((
            HintItem::new("Ctrl+E preview", 4),
            Some(HitTarget::ResumeAction(ResumeFooterAction::TogglePreview)),
        ));
    }
    items.extend([
        (
            HintItem::new("Ctrl+F fork", 5),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Fork)),
        ),
        (
            HintItem::new("Ctrl+R rename", 6),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Rename)),
        ),
        (
            HintItem::new("Ctrl+D delete", 7),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Delete)),
        ),
        (
            HintItem::new("Esc close", 1),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Close)),
        ),
    ]);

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

fn render_resume_delete_prompt(
    view: ResumeRenderCtx<'_>,
    id: &str,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    let prompt = format!("Delete session {id}? [y/N]");
    let rendered = truncate_to_width(
        &prompt,
        usize::from(inner.width),
        view.config.glyphs.is_ascii(),
    );
    if rendered.ends_with("[y/N]") {
        let suffix_col = rendered.width().saturating_sub("[y/N]".width());
        hits.push_row_span(
            inner,
            0,
            suffix_col,
            2,
            HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(true)),
        );
        hits.push_row_span(
            inner,
            0,
            suffix_col + 3,
            2,
            HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(false)),
        );
    }
    let line = Line::from(Span::styled(rendered, view.render.theme.overlay.selected));
    frame.render_widget(Paragraph::new(line), inner);
}

fn format_relative_age(now_ms: i64, updated_at_ms: i64) -> String {
    let diff_secs = now_ms.saturating_sub(updated_at_ms) / 1_000;
    if diff_secs < 60 {
        "just now".to_owned()
    } else if diff_secs < 3_600 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{}h ago", diff_secs / 3_600)
    } else {
        format!("{}d ago", diff_secs / 86_400)
    }
}

fn shorten_path(path: &str, ascii: bool) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let mut parts = path.split('/').filter(|part| !part.is_empty()).rev();
    let (Some(last), Some(prev), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return path.to_owned();
    };
    let ellipsis = if ascii { "..." } else { "…" };
    format!("{ellipsis}/{prev}/{last}")
}
