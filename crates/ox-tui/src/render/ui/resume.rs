//! Fullscreen searchable `/resume` session picker rendering.

use ox_core::session::{SessionEpoch, SessionSummary};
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
use crate::app::{App, ResumeRow, ResumeState};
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

    let rows = view.state.visible_rows(view.app.cwd());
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
        render_session_list(view, &rows, selected_idx, frame, list_area, hits);
        render_preview_pane(view, selected_row, true, frame, preview_area, hits);
        Some(preview_area.x)
    } else if view.state.show_preview {
        render_preview_pane(view, selected_row, false, frame, body_area, hits);
        None
    } else {
        render_session_list(view, &rows, selected_idx, frame, body_area, hits);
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

    let selected_is_epoch = matches!(selected_row, Some(ResumeRow::Epoch { .. }));
    render_resume_footer(
        view,
        body_area.width,
        selected_is_epoch,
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
    rows: &[ResumeRow<'_>],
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
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let range = visible_window(rows.len(), selected_idx, max_rows);
    let now = now_millis();
    let sep = hint_separator(ascii);
    let gutter_width = search_icon_prefix(&view.config.glyphs.search).width();
    let meta_indent = list_item_prefix(false, gutter_width);
    let layout = RowListLayout {
        now,
        gutter_width,
        meta_indent: &meta_indent,
        sep,
        inner_width,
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
    layout: SessionTitleLayout<'_>,
) -> (Line<'static>, Option<(usize, usize)>) {
    let ascii = view.config.glyphs.is_ascii();
    let is_current = view.app.session_id() == Some(session.id.as_str());
    let is_fork = session.parent_session_id.is_some();
    let title = if session.title.trim().is_empty() {
        "(untitled)"
    } else {
        session.title.as_str()
    };

    let marker = list_item_prefix(layout.is_selected, layout.gutter_width);
    let tree_prefix = tree_row_prefix(
        layout.depth,
        layout.ancestor_continuations,
        layout.is_last_sibling,
        ascii,
    );
    let chevron = match layout.fold {
        FoldState::Leaf => "",
        FoldState::Collapsed => {
            if ascii {
                "> "
            } else {
                "▶ "
            }
        }
        FoldState::Expanded => {
            if ascii {
                "v "
            } else {
                "▼ "
            }
        }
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
    let title_style = if layout.is_selected {
        view.render.theme.overlay.selected
    } else if layout.is_search_context {
        view.render.theme.chrome.muted
    } else {
        view.render.theme.overlay.title
    };

    let badges_width =
        usize::from(is_current) * " [current]".width() + usize::from(is_fork) * " [fork]".width();
    let mut row1 = Vec::new();
    let show_badges = if layout.inner_width <= prefix_w {
        row1.push(Span::styled(
            truncate_to_width(&prefix, layout.inner_width, ascii),
            title_style,
        ));
        false
    } else if prefix_w + title.width() + badges_width <= layout.inner_width
        || prefix_w + badges_width + 4 <= layout.inner_width
    {
        let title_budget = layout.inner_width - prefix_w - badges_width;
        row1.push(Span::styled(prefix, title_style));
        row1.push(Span::styled(
            truncate_to_width(title, title_budget, ascii),
            title_style,
        ));
        true
    } else {
        row1.push(Span::styled(prefix, title_style));
        row1.push(Span::styled(
            truncate_to_width(title, layout.inner_width - prefix_w, ascii),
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
    (Line::from(row1), chevron_span)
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
    let msg_word = if summary.message_count == 1 {
        "msg"
    } else {
        "msgs"
    };
    let branches_part = if descendant_count > 0 {
        let word = if descendant_count == 1 {
            "branch"
        } else {
            "branches"
        };
        format!("{sep}{descendant_count} {word}")
    } else {
        String::new()
    };
    let compactions_part = if summary.compaction_count > 0 {
        let word = if summary.compaction_count == 1 {
            "compaction"
        } else {
            "compactions"
        };
        format!("{sep}{} {word}", summary.compaction_count)
    } else {
        String::new()
    };
    let short_dir = shorten_path(&summary.working_dir, ascii);
    let meta = format!(
        "{}{tree_meta}{age}{sep}{}{sep}{} {msg_word}{branches_part}{compactions_part}{sep}{short_dir}",
        layout.meta_indent, summary.model, summary.message_count
    );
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
    let marker = list_item_prefix(is_selected, layout.gutter_width);
    let tree_prefix = tree_row_prefix(depth, ancestor_continuations, is_last_sibling, ascii);
    let icon = if ascii { "" } else { "⏱ " };
    let msg_word = if epoch.message_count == 1 {
        "msg"
    } else {
        "msgs"
    };
    let label = format!(
        "{marker}{tree_prefix}{icon}Epoch {}{sep}{} {msg_word}",
        epoch.epoch_index, epoch.message_count
    );
    let label_style = if is_selected {
        view.render.theme.overlay.selected
    } else {
        view.render.theme.chrome.muted
    };
    let line1 = Line::from(Span::styled(
        truncate_to_width(&label, layout.inner_width, ascii),
        label_style,
    ));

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

    let Some(row) = selected else {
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

    let mut lines = build_preview_header(view, row, ascii);

    if view.state.preview_entries.is_empty() {
        let empty_text = match row {
            ResumeRow::Session { .. } => "No messages in this session yet.",
            ResumeRow::Epoch { .. } => "No messages in this epoch.",
        };
        lines.push(Line::from(Span::styled(
            empty_text,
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

fn build_preview_header(
    view: ResumeRenderCtx<'_>,
    row: &ResumeRow<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    match row {
        ResumeRow::Session {
            summary, expanded, ..
        } => {
            let title = if summary.title.trim().is_empty() {
                "(untitled)"
            } else {
                summary.title.as_str()
            };
            let mut header = vec![
                Line::from(vec![
                    Span::styled(title.to_owned(), view.render.theme.overlay.title),
                    Span::styled(
                        format!("  ({})", summary.id),
                        view.render.theme.chrome.muted,
                    ),
                ]),
                Line::default(),
            ];
            if !expanded && summary.compaction_count > 0 {
                let word = if summary.compaction_count == 1 {
                    "epoch"
                } else {
                    "epochs"
                };
                let banner = if ascii {
                    format!(
                        "^ {} compacted {word} (press -> to expand)",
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
            let msg_word = if epoch.message_count == 1 {
                "msg"
            } else {
                "msgs"
            };
            let mut header = vec![Line::from(vec![
                Span::styled(
                    format!(
                        "Epoch {} ({} {msg_word})",
                        epoch.epoch_index, epoch.message_count
                    ),
                    view.render.theme.overlay.title,
                ),
                Span::styled(
                    format!("  ({})", session.id),
                    view.render.theme.chrome.muted,
                ),
            ])];
            if let Some(summary) = &epoch.summary_preview {
                header.push(Line::from(Span::styled(
                    format!("Summary: {summary}"),
                    view.render.theme.chrome.muted,
                )));
            }
            header.push(Line::default());
            header
        }
    }
}

fn render_resume_footer(
    view: ResumeRenderCtx<'_>,
    body_width: u16,
    selected_is_epoch: bool,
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

    let items = build_resume_footer_hints(body_width, selected_is_epoch);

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

fn build_resume_footer_hints(
    body_width: u16,
    selected_is_epoch: bool,
) -> Vec<(HintItem<'static>, Option<HitTarget>)> {
    let mut items = vec![
        (HintItem::new("↑/↓ select", 2), None),
        (HintItem::new("←/→ fold", 3), None),
        (
            HintItem::new("Tab scope", 4),
            Some(HitTarget::ResumeAction(ResumeFooterAction::ToggleScope)),
        ),
    ];
    let primary = if selected_is_epoch {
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
            HintItem::new("Ctrl+E preview", 5),
            Some(HitTarget::ResumeAction(ResumeFooterAction::TogglePreview)),
        ));
    }
    if !selected_is_epoch {
        items.extend([
            (
                HintItem::new("Ctrl+F fork", 6),
                Some(HitTarget::ResumeAction(ResumeFooterAction::Fork)),
            ),
            (
                HintItem::new("Ctrl+R rename", 7),
                Some(HitTarget::ResumeAction(ResumeFooterAction::Rename)),
            ),
            (
                HintItem::new("Ctrl+D delete", 8),
                Some(HitTarget::ResumeAction(ResumeFooterAction::Delete)),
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
