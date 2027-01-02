//! Dockable searchable `/resume` session picker rendering.

use std::collections::{HashMap, HashSet};

use ox_core::session::{SessionArchiveFilter, SessionEpoch, SessionSummary};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::hint_bar::{
    HintItem, hint_separator, nav_horizontal_key, nav_vertical_key, render_interactive_hint_bar,
};
use super::primitives::{
    InlineDraftFooter, WIDE_SPLIT_MIN_WIDTH, bordered_block, disclosure_chevron,
    format_relative_age, highlight_selected_row, list_item_prefix, place_line_cursor,
    render_divider, render_fullscreen_notice_footer, render_inline_draft_footer,
    render_notice_footer_message, render_scrolled_lines, search_icon_prefix,
    slice_sanitized_input_window, split_fullscreen_content, visible_window,
};
use super::transcript::render_preview_entries;
use crate::app::{App, ResumeRow, ResumeState};
use crate::render::hit_map::{HitMap, HitTarget, ResumeFooterAction};
use crate::render::wrapping::{truncate_to_width, wrap_markdown_lines};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

const SEARCH_CHIP_MIN_GAP: usize = 2;
const SEARCH_COUNT_MIN_GAP: usize = 1;

#[derive(Clone, Copy)]
pub(super) struct ResumeRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) state: &'a ResumeState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
}

pub(super) fn render_resume(
    view: ResumeRenderCtx<'_>,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let (search_area, top_divider, body_area, bottom_divider) =
        split_fullscreen_content(content_area);

    let rows = view.state.visible_rows();
    let selected_idx = if rows.is_empty() {
        0
    } else {
        view.state.selected.min(rows.len() - 1)
    };
    let selected_row = rows.get(selected_idx);
    let shown_sessions = rows
        .iter()
        .filter(|row| matches!(row, ResumeRow::Session { .. }))
        .count();

    render_search_bar(view, shown_sessions, frame, search_area, hits);

    let is_wide = body_area.width >= WIDE_SPLIT_MIN_WIDTH;

    let junction_x = if is_wide {
        let [list_area, preview_area] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(body_area);
        render_session_list(view, &rows, selected_idx, true, frame, list_area, hits);
        render_preview_pane(view, selected_row, true, frame, preview_area, hits);
        Some(preview_area.x)
    } else if view.state.show_preview {
        render_preview_pane(view, selected_row, false, frame, body_area, hits);
        None
    } else {
        render_session_list(view, &rows, selected_idx, false, frame, body_area, hits);
        None
    };

    let ascii = view.config.glyphs.is_ascii();
    if let Some(area) = top_divider {
        render_divider(
            view.render.theme.chrome.border,
            ascii,
            junction_x.map(|x| (x, true)),
            frame,
            area,
        );
    }
    if let Some(area) = bottom_divider {
        render_divider(
            view.render.theme.chrome.border,
            ascii,
            junction_x.map(|x| (x, false)),
            frame,
            area,
        );
    }

    let selected_is_epoch = matches!(selected_row, Some(ResumeRow::Epoch { .. }));
    let selected_is_archived = matches!(
        selected_row,
        Some(ResumeRow::Session {
            is_archived: true,
            ..
        })
    );
    let selected_is_foldable = matches!(
        selected_row,
        Some(ResumeRow::Session {
            expandable: true,
            ..
        })
    );
    render_resume_footer(
        view,
        body_area.width,
        ResumeFooterSelection {
            is_epoch: selected_is_epoch,
            is_archived: selected_is_archived,
            is_foldable: selected_is_foldable,
        },
        frame,
        footer_area,
        hits,
    );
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
    let total = view.state.sessions_matching_archive_filter_count();
    let chip_bg = (!ascii)
        .then_some(view.render.theme.chrome.status_bar.bg)
        .flatten()
        .filter(|&bg| bg != Color::Reset);
    let soft_chips = chip_bg.is_some();
    let scope_badge = match (soft_chips, view.state.all_projects) {
        (true, true) => " All Projects ",
        (true, false) => " Current Folder ",
        (false, true) => "[All Projects]",
        (false, false) => "[Current Folder]",
    };
    let archive_badge = match (soft_chips, view.state.archive_filter) {
        (true, SessionArchiveFilter::Active) => " Active ",
        (true, SessionArchiveFilter::Archived) => " Archived ",
        (true, SessionArchiveFilter::All) => " All ",
        (false, SessionArchiveFilter::Active) => "[Active]",
        (false, SessionArchiveFilter::Archived) => "[Archived]",
        (false, SessionArchiveFilter::All) => "[All]",
    };
    let chip_style = |is_override: bool| {
        let base = if is_override {
            view.render.theme.overlay.title
        } else {
            view.render.theme.chrome.muted
        };
        match chip_bg {
            Some(bg) => base.bg(bg),
            None => base,
        }
    };
    let scope_style = chip_style(view.state.all_projects);
    let archive_style = chip_style(view.state.archive_filter != SessionArchiveFilter::Active);
    let count_text = format!("({shown}/{total})");
    let icon_prefix = search_icon_prefix(&view.config.glyphs.search);
    let icon_style = view.render.theme.chrome.border_focused;
    let icon_w = icon_prefix.width();
    if icon_w >= inner_width {
        let icon = truncate_to_width(&view.config.glyphs.search, inner_width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(icon, icon_style))),
            area,
        );
        return;
    }

    let is_empty = view.state.query.is_empty();
    let query_style = if is_empty {
        view.render.theme.chrome.muted
    } else {
        view.render.theme.overlay.item
    };
    let after_icon = inner_width - icon_w;
    let both_cluster_w = scope_badge.width() + 1 + archive_badge.width() + 1 + count_text.width();
    let full_query = if is_empty {
        "Search sessions by title, id, model, or path..."
    } else {
        view.state.query.as_str()
    };
    let query = if full_query.width() + SEARCH_CHIP_MIN_GAP + both_cluster_w <= after_icon {
        full_query
    } else if is_empty {
        "Search..."
    } else {
        view.state.query.as_str()
    };

    let min_query_w = if is_empty { "Search...".width() } else { 4 };
    let mut spans = vec![Span::styled(icon_prefix, icon_style)];
    let rel_cursor = fit_search_bar_content(
        SearchBarFit {
            area,
            icon_w,
            after_icon,
            is_empty,
            query,
            cursor: view.state.query_cursor,
            query_style,
            min_query_w,
            scope_badge,
            scope_style,
            archive_badge,
            archive_style,
            count_text,
            ascii,
        },
        view,
        &mut spans,
        hits,
    );

    frame.render_widget(Paragraph::new(Line::from(spans)), area);

    if view.state.renaming.is_none() && view.state.confirm_delete.is_none() {
        place_line_cursor(area, icon_w.saturating_add(rel_cursor), frame);
    }
}

struct SearchBarFit<'a> {
    area: Rect,
    icon_w: usize,
    after_icon: usize,
    is_empty: bool,
    query: &'a str,
    cursor: usize,
    query_style: Style,
    min_query_w: usize,
    scope_badge: &'a str,
    scope_style: Style,
    archive_badge: &'a str,
    archive_style: Style,
    count_text: String,
    ascii: bool,
}

fn fit_search_bar_content<'a>(
    fit: SearchBarFit<'a>,
    view: ResumeRenderCtx<'_>,
    spans: &mut Vec<Span<'a>>,
    hits: &mut HitMap,
) -> usize {
    let both_cluster_w =
        fit.scope_badge.width() + 1 + fit.archive_badge.width() + 1 + fit.count_text.width();
    let scope_cluster_w = fit.scope_badge.width() + 1 + fit.count_text.width();
    let count_w = fit.count_text.width();
    let fit_query = |budget: usize| -> (String, usize) {
        if fit.is_empty {
            (truncate_to_width(fit.query, budget, fit.ascii), 0)
        } else {
            slice_sanitized_input_window(fit.query, fit.cursor, budget)
        }
    };

    let tier = if SEARCH_CHIP_MIN_GAP + both_cluster_w + fit.min_query_w <= fit.after_icon {
        Some((
            SEARCH_CHIP_MIN_GAP,
            both_cluster_w,
            Some((fit.scope_badge, fit.scope_style)),
            Some((fit.archive_badge, fit.archive_style)),
        ))
    } else if SEARCH_CHIP_MIN_GAP + scope_cluster_w + 4 <= fit.after_icon {
        Some((
            SEARCH_CHIP_MIN_GAP,
            scope_cluster_w,
            Some((fit.scope_badge, fit.scope_style)),
            None,
        ))
    } else if SEARCH_COUNT_MIN_GAP + count_w + 4 <= fit.after_icon {
        Some((SEARCH_COUNT_MIN_GAP, count_w, None, None))
    } else {
        None
    };

    let Some((gap, cluster_w, scope_badge, archive_badge)) = tier else {
        let (fitted_query, rel_cursor) = fit_query(fit.after_icon);
        spans.push(Span::styled(fitted_query, fit.query_style));
        return rel_cursor;
    };

    let budget = fit.after_icon - gap - cluster_w;
    let (fitted_query, rel_cursor) = fit_query(budget);
    let pad = fit
        .after_icon
        .saturating_sub(fitted_query.width() + cluster_w);
    let right_start = fit.icon_w + fitted_query.width() + pad;
    let muted = view.render.theme.chrome.muted;
    spans.push(Span::styled(fitted_query, fit.query_style));
    spans.push(Span::styled(" ".repeat(pad), muted));
    if let Some((scope_badge, scope_style)) = scope_badge {
        hits.push_row_span(
            fit.area,
            0,
            right_start,
            scope_badge.width(),
            HitTarget::ResumeScopeToggle,
        );
        spans.push(Span::styled(scope_badge, scope_style));
        if let Some((badge, style)) = archive_badge {
            let archive_col = right_start + scope_badge.width() + 1;
            hits.push_row_span(
                fit.area,
                0,
                archive_col,
                badge.width(),
                HitTarget::ResumeArchiveToggle,
            );
            spans.push(Span::styled(" ", muted));
            spans.push(Span::styled(badge, style));
        }
        spans.push(Span::styled(" ", muted));
    }
    spans.push(Span::styled(fit.count_text, muted));
    rel_cursor
}

fn render_session_list(
    view: ResumeRenderCtx<'_>,
    rows: &[ResumeRow<'_>],
    selected_idx: usize,
    has_right_divider: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner_width_u16 = area.width.saturating_sub(u16::from(has_right_divider));
    hits.push_selectable(Rect::new(area.x, area.y, inner_width_u16, area.height));
    let inner_width = usize::from(inner_width_u16);
    let ascii = view.config.glyphs.is_ascii();
    let max_rows = (usize::from(area.height) / 2).max(1);
    view.state.list_page_size.set(max_rows);
    if rows.is_empty() {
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
        if view.state.archive_filter == SessionArchiveFilter::Active
            && view.state.has_archived_sessions()
        {
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    "Press Shift+Tab to view archived sessions.",
                    inner_width,
                    ascii,
                ),
                view.render.theme.chrome.muted,
            )));
        }
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let range = visible_window(rows.len(), selected_idx, max_rows);
    let now = view.app.wall_clock_now_ms();
    let sep = hint_separator(ascii);
    let gutter_width = search_icon_prefix(&view.config.glyphs.search).width();
    let meta_indent = list_item_prefix(false, gutter_width, ascii);
    let dir_labels = resolve_session_dir_labels(rows);
    let layout = RowListLayout {
        now,
        gutter_width,
        meta_indent: &meta_indent,
        sep,
        inner_width,
        dir_labels: &dir_labels,
    };
    let mut lines = Vec::with_capacity(range.len() * 2);

    for (offset, idx) in range.enumerate() {
        let is_selected = idx == selected_idx;
        let row_y = area
            .y
            .saturating_add(u16::try_from(offset.saturating_mul(2)).unwrap_or(u16::MAX));
        let row_rect = Rect::new(area.x, row_y, area.width, 2).intersection(area);
        hits.push(row_rect, HitTarget::ResumeSessionRow(idx));

        let (line_a, line_b, chevron_span) =
            render_resume_row(view, &rows[idx], is_selected, layout);
        lines.push(line_a);
        lines.push(line_b);

        if let Some((col, width)) = chevron_span {
            hits.push_row_span(
                area,
                offset.saturating_mul(2),
                col,
                width,
                HitTarget::ResumeChevron(idx),
            );
        }
    }

    frame.render_widget(Paragraph::new(lines), area);
}

#[derive(Clone, Copy)]
struct RowListLayout<'a> {
    now: i64,
    gutter_width: usize,
    meta_indent: &'a str,
    sep: &'a str,
    inner_width: usize,
    dir_labels: &'a HashMap<String, String>,
}

fn render_resume_row(
    view: ResumeRenderCtx<'_>,
    row: &ResumeRow<'_>,
    is_selected: bool,
    layout: RowListLayout<'_>,
) -> (Line<'static>, Line<'static>, Option<(usize, usize)>) {
    let ascii = view.config.glyphs.is_ascii();
    match row {
        ResumeRow::Session {
            summary,
            depth,
            expandable,
            expanded,
            descendant_count,
            ancestor_continuations,
            is_last_sibling,
            is_archived,
            is_search_context,
            ..
        } => {
            let fold = match (*expandable, *expanded) {
                (false, _) => FoldState::Leaf,
                (true, false) => FoldState::Collapsed,
                (true, true) => FoldState::Expanded,
            };
            let (title_line, chevron_span) = build_session_title_line(
                view,
                summary,
                *is_archived,
                SessionTitleLayout {
                    depth: *depth,
                    fold,
                    ancestor_continuations,
                    is_last_sibling: *is_last_sibling,
                    is_search_context: *is_search_context,
                    is_selected,
                    gutter_width: layout.gutter_width,
                    inner_width: layout.inner_width,
                },
            );
            let tree_meta =
                tree_meta_prefix(*depth, ancestor_continuations, *is_last_sibling, ascii);
            let meta_line =
                build_session_meta_line(view, summary, *descendant_count, &tree_meta, layout);
            (title_line, meta_line, chevron_span)
        }

        ResumeRow::Epoch {
            epoch,
            depth,
            ancestor_continuations,
            is_last_sibling,
            ..
        } => {
            let (epoch_title, epoch_preview) = build_epoch_lines(
                view,
                epoch,
                *depth,
                ancestor_continuations,
                *is_last_sibling,
                is_selected,
                layout,
            );
            (epoch_title, epoch_preview, None)
        }
    }
}

#[derive(Clone, Copy)]
enum FoldState {
    Leaf,
    Collapsed,
    Expanded,
}

#[derive(Clone, Copy)]
struct SessionTitleLayout<'a> {
    depth: usize,
    fold: FoldState,
    ancestor_continuations: &'a [bool],
    is_last_sibling: bool,
    is_search_context: bool,
    is_selected: bool,
    gutter_width: usize,
    inner_width: usize,
}

fn build_session_title_line(
    view: ResumeRenderCtx<'_>,
    session: &SessionSummary,
    is_archived: bool,
    layout: SessionTitleLayout<'_>,
) -> (Line<'static>, Option<(usize, usize)>) {
    let ascii = view.config.glyphs.is_ascii();
    let is_current = view.app.session_id() == Some(session.id.as_str());
    let is_fork = session.parent_session_id.is_some();
    let clean_title = crate::sanitize_body_line(&session.title);
    let title = if clean_title.trim().is_empty() {
        "(untitled)"
    } else {
        clean_title.as_ref()
    };

    let marker = list_item_prefix(layout.is_selected, layout.gutter_width, ascii);
    let tree_prefix = tree_row_prefix(
        layout.depth,
        layout.ancestor_continuations,
        layout.is_last_sibling,
        ascii,
    );
    let chevron = match layout.fold {
        FoldState::Leaf => String::new(),
        FoldState::Collapsed => disclosure_chevron(&view.config.glyphs, false),
        FoldState::Expanded => disclosure_chevron(&view.config.glyphs, true),
    };

    let chevron_span = if matches!(layout.fold, FoldState::Leaf) {
        None
    } else {
        let col = marker.width() + tree_prefix.width();
        let width = chevron.width();
        if col < layout.inner_width {
            Some((col, width))
        } else {
            None
        }
    };

    let prefix = format!("{marker}{tree_prefix}{chevron}");
    let prefix_w = prefix.width();
    let prefix_style = view.render.theme.chrome.muted;
    let title_style = if layout.is_search_context {
        view.render.theme.chrome.muted
    } else {
        view.render.theme.overlay.item.add_modifier(Modifier::BOLD)
    };

    let live_badge = view.state.live_sessions.get(&session.id);
    let live_label = live_badge.map(|badge| format!(" {}", badge.label(ascii)));
    let badges_width = live_label.as_deref().map_or(0, UnicodeWidthStr::width)
        + usize::from(is_current) * " [current]".width()
        + usize::from(is_fork) * " [fork]".width()
        + usize::from(is_archived) * " [archived]".width();
    let mut row1 = Vec::new();
    let show_badges = if layout.inner_width <= prefix_w {
        row1.push(Span::styled(
            truncate_to_width(&prefix, layout.inner_width, ascii),
            prefix_style,
        ));
        false
    } else if prefix_w + title.width() + badges_width <= layout.inner_width
        || prefix_w + badges_width + 4 <= layout.inner_width
    {
        let title_budget = layout.inner_width - prefix_w - badges_width;
        row1.push(Span::styled(prefix, prefix_style));
        row1.push(Span::styled(
            truncate_to_width(title, title_budget, ascii),
            title_style,
        ));
        true
    } else {
        row1.push(Span::styled(prefix, prefix_style));
        row1.push(Span::styled(
            truncate_to_width(title, layout.inner_width - prefix_w, ascii),
            title_style,
        ));
        false
    };
    if show_badges {
        if let (Some(badge), Some(label)) = (live_badge, live_label) {
            let style = match badge.state.as_str() {
                "waiting_permission" | "waiting_elicitation" => {
                    view.render.theme.tool.running.add_modifier(Modifier::BOLD)
                }
                "running" => view.render.theme.tool.running,
                _ => view.render.theme.tool.ok,
            };
            row1.push(Span::styled(label, style));
        }
        if is_current {
            row1.push(Span::styled(" [current]", view.render.theme.chrome.muted));
        }
        if is_fork {
            row1.push(Span::styled(" [fork]", view.render.theme.chrome.muted));
        }
        if is_archived {
            row1.push(Span::styled(" [archived]", view.render.theme.chrome.muted));
        }
    }
    let line = Line::from(row1);
    let line = if layout.is_selected {
        highlight_selected_row(line, layout.inner_width, view.render.theme.overlay.selected)
    } else {
        line
    };
    (line, chevron_span)
}

fn build_session_meta_line(
    view: ResumeRenderCtx<'_>,
    summary: &SessionSummary,
    descendant_count: usize,
    tree_meta: &str,
    layout: RowListLayout<'_>,
) -> Line<'static> {
    let ascii = view.config.glyphs.is_ascii();
    let sep = layout.sep;
    let age = format_relative_age(layout.now, summary.updated_at);
    let msg_count = summary.message_count;
    let msg_word = crate::pluralize(msg_count, "msg", "msgs");
    let dir_key = normalize_working_dir(&summary.working_dir);

    let mut parts = vec![age];
    if let Some(dir_label) = layout.dir_labels.get(&dir_key) {
        parts.push(dir_label.clone());
    }
    parts.push(format!("{msg_count} {msg_word}"));
    if descendant_count > 0 {
        let word = crate::pluralize(descendant_count, "branch", "branches");
        parts.push(format!("{descendant_count} {word}"));
    }
    if summary.compaction_count > 0 {
        let count = summary.compaction_count;
        let word = crate::pluralize(count, "compaction", "compactions");
        parts.push(format!("{count} {word}"));
    }

    let indent = layout.meta_indent;
    let joined = parts.join(sep);
    let meta = format!("{indent}{tree_meta}{joined}");
    Line::from(Span::styled(
        truncate_to_width(&meta, layout.inner_width, ascii),
        view.render.theme.chrome.muted,
    ))
}

fn build_epoch_lines(
    view: ResumeRenderCtx<'_>,
    epoch: &SessionEpoch,
    depth: usize,
    ancestor_continuations: &[bool],
    is_last_sibling: bool,
    is_selected: bool,
    layout: RowListLayout<'_>,
) -> (Line<'static>, Line<'static>) {
    let ascii = view.config.glyphs.is_ascii();
    let sep = layout.sep;
    let marker = list_item_prefix(is_selected, layout.gutter_width, ascii);
    let tree_prefix = tree_row_prefix(depth, ancestor_continuations, is_last_sibling, ascii);
    let icon = if ascii { "" } else { "⏱ " };
    let msg_word = crate::pluralize(epoch.message_count, "msg", "msgs");
    let label = format!(
        "{marker}{tree_prefix}{icon}Epoch {}{sep}{} {msg_word}",
        epoch.epoch_index, epoch.message_count
    );
    let line1 = Line::from(Span::styled(
        truncate_to_width(&label, layout.inner_width, ascii),
        view.render.theme.chrome.muted,
    ));
    let line1 = if is_selected {
        highlight_selected_row(
            line1,
            layout.inner_width,
            view.render.theme.overlay.selected,
        )
    } else {
        line1
    };

    let tree_meta = tree_meta_prefix(depth, ancestor_continuations, is_last_sibling, ascii);
    let preview = epoch
        .first_user_preview
        .as_deref()
        .or(epoch.summary_preview.as_deref())
        .unwrap_or("(no preview)");
    let line2_text = format!("{}{tree_meta}{preview}", layout.meta_indent);
    let line2 = Line::from(Span::styled(
        truncate_to_width(&line2_text, layout.inner_width, ascii),
        view.render.theme.chrome.muted,
    ));

    (line1, line2)
}

fn tree_row_prefix(
    depth: usize,
    ancestor_continuations: &[bool],
    is_last_sibling: bool,
    ascii: bool,
) -> String {
    if depth == 0 {
        return String::new();
    }
    let mut prefix = String::with_capacity(depth * 4);
    push_ancestor_continuations(&mut prefix, ancestor_continuations, ascii);
    if is_last_sibling {
        prefix.push_str(if ascii { "`- " } else { "└─ " });
    } else {
        prefix.push_str(if ascii { "|- " } else { "├─ " });
    }
    prefix
}

fn tree_meta_prefix(
    depth: usize,
    ancestor_continuations: &[bool],
    is_last_sibling: bool,
    ascii: bool,
) -> String {
    if depth == 0 {
        return String::new();
    }
    let mut prefix = String::with_capacity(depth * 4);
    push_ancestor_continuations(&mut prefix, ancestor_continuations, ascii);
    if is_last_sibling {
        prefix.push_str("   ");
    } else {
        prefix.push_str(if ascii { "|  " } else { "│  " });
    }
    prefix
}

fn push_ancestor_continuations(prefix: &mut String, ancestor_continuations: &[bool], ascii: bool) {
    for &continues in ancestor_continuations {
        if continues {
            prefix.push_str(if ascii { "|  " } else { "│  " });
        } else {
            prefix.push_str("   ");
        }
    }
}

fn render_preview_pane(
    view: ResumeRenderCtx<'_>,
    selected: Option<&ResumeRow<'_>>,
    with_left_border: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::ResumePreviewPane);
    let ascii = view.config.glyphs.is_ascii();
    let inner = if with_left_border {
        let block = bordered_block(
            Borders::LEFT,
            false,
            view.render.theme.chrome.border,
            ascii,
            1,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    hits.push_selectable(inner);

    let Some(row) = selected else {
        _ = view.state.preview_scroll.record_viewport(0, 0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No session selected.",
                view.render.theme.chrome.muted,
            ))),
            inner,
        );
        return;
    };

    let mut header = build_preview_header(view, row, ascii);
    if view.state.preview_entries.is_empty() {
        let empty_text = match row {
            ResumeRow::Session { .. } => "No messages in this session yet.",
            ResumeRow::Epoch { .. } => "No messages in this epoch.",
        };
        header.push(Line::from(Span::styled(
            empty_text,
            view.render.theme.chrome.muted,
        )));
    }
    let mut wrapped = wrap_markdown_lines(&header, usize::from(inner.width));
    if !view.state.preview_entries.is_empty() {
        wrapped.extend(render_preview_entries(
            &view.state.preview_entries,
            view.render,
            view.config,
            inner.width,
            view.app.task_clock_now(),
        ));
    }

    _ = render_scrolled_lines(&wrapped, &view.state.preview_scroll, frame, inner);
}

fn build_preview_header(
    view: ResumeRenderCtx<'_>,
    row: &ResumeRow<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    match row {
        ResumeRow::Session {
            summary, expanded, ..
        } => {
            let clean_title = crate::sanitize_body_line(&summary.title);
            let title = if clean_title.trim().is_empty() {
                "(untitled)"
            } else {
                clean_title.as_ref()
            };
            let mut header = vec![
                Line::from(vec![
                    Span::styled(title.to_owned(), view.render.theme.overlay.title),
                    Span::styled(
                        format!("  ({})", crate::sanitize_body_line(&summary.id)),
                        view.render.theme.chrome.muted,
                    ),
                ]),
                Line::default(),
            ];
            if !expanded && summary.compaction_count > 0 {
                let word = crate::pluralize(summary.compaction_count, "epoch", "epochs");
                let banner = if ascii {
                    format!(
                        "^ {} compacted {word} (press Right to expand)",
                        summary.compaction_count
                    )
                } else {
                    format!(
                        "↑ {} compacted {word} (press → to expand)",
                        summary.compaction_count
                    )
                };
                header.push(Line::from(Span::styled(
                    banner,
                    view.render.theme.chrome.muted,
                )));
                header.push(Line::default());
            }
            header
        }

        ResumeRow::Epoch { session, epoch, .. } => {
            let msg_word = crate::pluralize(epoch.message_count, "msg", "msgs");
            let mut header = vec![Line::from(vec![
                Span::styled(
                    format!(
                        "Epoch {} ({} {msg_word})",
                        epoch.epoch_index, epoch.message_count
                    ),
                    view.render.theme.overlay.title,
                ),
                Span::styled(
                    format!("  ({})", crate::sanitize_body_line(&session.id)),
                    view.render.theme.chrome.muted,
                ),
            ])];
            if let Some(summary) = &epoch.summary_preview {
                header.push(Line::from(Span::styled(
                    format!("Summary: {}", crate::sanitize_body_line(summary)),
                    view.render.theme.chrome.muted,
                )));
            }
            header.push(Line::default());
            header
        }
    }
}

#[derive(Clone, Copy)]
struct ResumeFooterSelection {
    is_epoch: bool,
    is_archived: bool,
    is_foldable: bool,
}

fn render_resume_footer(
    view: ResumeRenderCtx<'_>,
    body_width: u16,
    selection: ResumeFooterSelection,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let ascii = view.config.glyphs.is_ascii();

    if let Some(id) = &view.state.confirm_delete {
        render_resume_delete_prompt(view, id, frame, area, hits);
        return;
    }

    if let Some((_, draft)) = &view.state.renaming {
        render_inline_draft_footer(
            InlineDraftFooter {
                prefix: "Rename: ",
                draft,
                cursor: view.state.rename_cursor,
                submit_verb: "save",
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

    if let Some(notice) = view
        .app
        .fullscreen_notice_for(crate::app::NoticeSurface::Sessions)
    {
        render_fullscreen_notice_footer(notice, view.render, view.config, frame, area);
        return;
    }

    let v_nav = nav_vertical_key(ascii);
    let h_nav = nav_horizontal_key(ascii);
    let fold_hint = format!("{h_nav} fold");
    let items = build_resume_footer_hints(body_width, selection, v_nav, &fold_hint);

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

fn build_resume_footer_hints<'a>(
    body_width: u16,
    selection: ResumeFooterSelection,
    select_hint: &'a str,
    fold_hint: &'a str,
) -> Vec<(HintItem<'a>, Option<HitTarget>)> {
    let fold_priority = if selection.is_foldable { 4 } else { 10 };
    let mut items = vec![
        (HintItem::new(select_hint, 2), None),
        (HintItem::new(fold_hint, fold_priority), None),
        (
            HintItem::new("Tab scope", 3),
            Some(HitTarget::ResumeAction(ResumeFooterAction::ToggleScope)),
        ),
        (
            HintItem::new("Shift+Tab filter", 6),
            Some(HitTarget::ResumeAction(
                ResumeFooterAction::CycleArchiveFilter,
            )),
        ),
    ];
    let primary = if selection.is_epoch {
        (
            HintItem::new("Enter/Ctrl+F fork", 0),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Fork)),
        )
    } else {
        (
            HintItem::new("Enter resume", 0),
            Some(HitTarget::ResumeAction(ResumeFooterAction::Resume)),
        )
    };
    items.push(primary);
    if body_width < WIDE_SPLIT_MIN_WIDTH {
        items.push((
            HintItem::new("Ctrl+E preview", 3),
            Some(HitTarget::ResumeAction(ResumeFooterAction::TogglePreview)),
        ));
    }
    if !selection.is_epoch {
        let archive_label = if selection.is_archived {
            "Ctrl+A unarchive"
        } else {
            "Ctrl+A archive"
        };
        items.extend([
            (
                HintItem::new("Ctrl+F fork", 7),
                Some(HitTarget::ResumeAction(ResumeFooterAction::Fork)),
            ),
            (
                HintItem::new("Ctrl+R rename", 8),
                Some(HitTarget::ResumeAction(ResumeFooterAction::Rename)),
            ),
            (
                HintItem::new("Ctrl+D delete", 5),
                Some(HitTarget::ResumeAction(ResumeFooterAction::Delete)),
            ),
            (
                HintItem::new(archive_label, 4),
                Some(HitTarget::ResumeAction(ResumeFooterAction::ToggleArchive)),
            ),
        ]);
    }
    items.push((
        HintItem::new("Esc close", 1),
        Some(HitTarget::ResumeAction(ResumeFooterAction::Close)),
    ));
    items
}

fn render_resume_delete_prompt(
    view: ResumeRenderCtx<'_>,
    id: &str,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    let id = crate::sanitize_body_line(id);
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

fn normalize_working_dir(raw: &str) -> String {
    let clean = crate::sanitize_body_line(raw);
    let parts: Vec<&str> = clean
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        if clean.is_empty() {
            ".".to_owned()
        } else {
            "/".to_owned()
        }
    } else {
        parts.join("/")
    }
}

fn resolve_session_dir_labels(rows: &[ResumeRow<'_>]) -> HashMap<String, String> {
    resolve_dir_labels(rows.iter().filter_map(|row| match row {
        ResumeRow::Session { summary, .. } => Some(summary.working_dir.as_str()),
        ResumeRow::Epoch { .. } => None,
    }))
}

fn resolve_dir_labels<'a>(dirs: impl IntoIterator<Item = &'a str>) -> HashMap<String, String> {
    let distinct_dirs: HashSet<String> = dirs.into_iter().map(normalize_working_dir).collect();
    if distinct_dirs.len() <= 1 {
        return HashMap::new();
    }

    let mut labels = HashMap::with_capacity(distinct_dirs.len());
    let mut pending: Vec<&str> = distinct_dirs.iter().map(String::as_str).collect();

    let mut depth = 1usize;
    while !pending.is_empty() {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let candidates: Vec<(&str, bool)> = pending
            .iter()
            .map(|dir| {
                let (label, exhausted) = trailing_path_suffix(dir, depth);
                *counts.entry(label).or_insert(0) += 1;
                (label, exhausted)
            })
            .collect();

        let mut next_pending = Vec::new();
        for (dir, (label, exhausted)) in pending.into_iter().zip(candidates) {
            if counts[label] == 1 || exhausted {
                labels.insert(dir.to_owned(), label.to_owned());
            } else {
                next_pending.push(dir);
            }
        }
        pending = next_pending;
        depth += 1;
    }

    labels
}

fn trailing_path_suffix(dir: &str, depth: usize) -> (&str, bool) {
    if dir == "/" || dir == "." {
        return (dir, true);
    }
    let mut slashes_seen = 0usize;
    for (idx, ch) in dir.char_indices().rev() {
        if ch == '/' {
            slashes_seen += 1;
            if slashes_seen == depth {
                return (&dir[idx + 1..], false);
            }
        }
    }
    (dir, true)
}

#[cfg(test)]
mod tests {
    use super::{normalize_working_dir, resolve_dir_labels};

    #[test]
    fn resolve_dir_labels_collapses_trailing_slashes_into_single_dir() {
        let labels = resolve_dir_labels(["/home/u/app", "/home/u/app/"]);
        assert!(
            labels.is_empty(),
            "trailing slash variant must collapse into one directory: {labels:?}"
        );
    }

    #[test]
    fn resolve_dir_labels_handles_windows_backslashes_and_disambiguates() {
        let labels = resolve_dir_labels([r"C:\Users\alice\app", r"C:\Users\bob\app\"]);
        assert_eq!(
            labels
                .get(&normalize_working_dir(r"C:\Users\alice\app"))
                .map(String::as_str),
            Some("alice/app")
        );
        assert_eq!(
            labels
                .get(&normalize_working_dir(r"C:\Users\bob\app\"))
                .map(String::as_str),
            Some("bob/app")
        );
    }

    #[test]
    fn resolve_dir_labels_handles_depth_exhaustion_collision_and_root_or_empty() {
        let depth_labels = resolve_dir_labels(["/app", "/work/app"]);
        assert_eq!(
            depth_labels
                .get(&normalize_working_dir("/app"))
                .map(String::as_str),
            Some("app")
        );
        assert_eq!(
            depth_labels
                .get(&normalize_working_dir("/work/app"))
                .map(String::as_str),
            Some("work/app")
        );

        let root_labels = resolve_dir_labels(["/", ""]);
        assert_eq!(
            root_labels
                .get(&normalize_working_dir("/"))
                .map(String::as_str),
            Some("/")
        );
        assert_eq!(
            root_labels
                .get(&normalize_working_dir(""))
                .map(String::as_str),
            Some(".")
        );
    }
}
