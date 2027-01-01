//! Non-blocking completion popup rendering for slash commands, skills, and file triggers.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::primitives::{bordered_block, highlight_selected_row, list_item_prefix};
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

pub(super) const MAX_COMPLETION_ROWS: usize = 8;
const COMPLETION_SCROLLOFF: usize = 1;
const MIN_DESC_COL_WIDTH: usize = 12;

struct CompletionRowLayout {
    tag_col_width: usize,
    prefix_width: usize,
    text_col_width: usize,
    inner_width: usize,
    show_source_tag: bool,
    nerd: bool,
    ascii: bool,
}

pub(super) fn render_completion_popup(
    trigger: &ActiveTrigger,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::CompletionPopup);
    let ascii = config.glyphs.is_ascii();
    let visible_rows = usize::from(area.height.saturating_sub(1)).min(MAX_COMPLETION_ROWS);
    let range = trigger.resolve_visible_range(visible_rows, COMPLETION_SCROLLOFF);

    let mut block = bordered_block(Borders::TOP, false, ctx.theme.chrome.border, ascii, 0);
    if trigger.candidates.len() > range.len() {
        let up = if range.start > 0 {
            if ascii { "^" } else { "↑" }
        } else {
            ""
        };
        let down = if range.end < trigger.candidates.len() {
            if ascii { "v" } else { "↓" }
        } else {
            ""
        };
        let clamped_sel = trigger
            .selected
            .min(trigger.candidates.len().saturating_sub(1));
        let pos = clamped_sel + 1;
        let total = trigger.candidates.len();
        let indicator = format!(" {up}{pos}/{total}{down} ");
        block = block
            .title_top(Line::from(Span::styled(indicator, ctx.theme.chrome.muted)).right_aligned());
    }

    let inner = block.inner(area);
    hits.push_selectable(inner);
    frame.render_widget(block, area);

    let start = range.start;
    let visible = &trigger.candidates[range];
    let show_source_tag = trigger.candidates.first().is_some_and(|first| {
        trigger
            .candidates
            .iter()
            .any(|candidate| candidate.source_tag != first.source_tag)
    });
    let nerd = config.glyphs.is_nerd();
    let tag_col_width = if show_source_tag {
        trigger
            .candidates
            .iter()
            .map(|candidate| format_source_tag(candidate.source_tag, nerd).width())
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    let raw_text_col_width = trigger
        .candidates
        .iter()
        .map(|candidate| crate::sanitize_body_line(&candidate.insert_text).width())
        .max()
        .unwrap_or(0);
    let inner_width = usize::from(inner.width);
    let prefix_width = if show_source_tag {
        2 + tag_col_width + 1
    } else {
        2
    };
    let remaining = inner_width.saturating_sub(prefix_width);
    let has_any_description = trigger
        .candidates
        .iter()
        .any(|candidate| !candidate.description.is_empty());
    let text_col_width = if has_any_description && remaining > MIN_DESC_COL_WIDTH + 2 {
        raw_text_col_width.min(remaining - MIN_DESC_COL_WIDTH - 2)
    } else {
        raw_text_col_width
    };
    let layout = CompletionRowLayout {
        tag_col_width,
        prefix_width,
        text_col_width,
        inner_width,
        show_source_tag,
        nerd,
        ascii,
    };

    let lines: Vec<Line<'static>> = visible
        .iter()
        .enumerate()
        .map(|(offset, candidate)| {
            hits.push_row_span(
                inner,
                offset,
                0,
                usize::from(inner.width),
                HitTarget::CompletionRow(start + offset),
            );
            let is_selected = start + offset == trigger.selected;
            let line = fit_completion_row(candidate, is_selected, ctx.theme.chrome.muted, &layout);
            if is_selected {
                highlight_selected_row(line, layout.inner_width, ctx.theme.overlay.selected)
            } else {
                line
            }
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
}

fn fit_completion_row(
    candidate: &TriggerCandidate,
    is_selected: bool,
    row_style: Style,
    layout: &CompletionRowLayout,
) -> Line<'static> {
    if layout.inner_width == 0 {
        return Line::default();
    }
    let marker = list_item_prefix(is_selected, 2, layout.ascii);
    let display_tag = layout
        .show_source_tag
        .then(|| format_source_tag(candidate.source_tag, layout.nerd));
    if layout.prefix_width >= layout.inner_width {
        let raw = if let Some(tag) = display_tag {
            format!("{marker}{tag}")
        } else {
            marker
        };
        let compact = truncate_to_width(&raw, layout.inner_width, layout.ascii);
        return Line::from(Span::styled(compact, row_style));
    }

    let remaining = layout.inner_width - layout.prefix_width;
    let mut spans = vec![Span::styled(marker, row_style)];
    if let Some(tag) = display_tag {
        let tag_pad = " ".repeat(layout.tag_col_width.saturating_sub(tag.width()));
        spans.push(Span::styled(format!("{tag}{tag_pad} "), row_style));
    }
    let insert_text = crate::sanitize_body_line(&candidate.insert_text);
    let description = crate::sanitize_body_line(&candidate.description);
    if description.is_empty() || layout.text_col_width + 2 >= remaining {
        let fitted_text = truncate_to_width(&insert_text, remaining, layout.ascii);
        spans.push(Span::styled(fitted_text, row_style));
    } else {
        let fitted_text = truncate_to_width(&insert_text, layout.text_col_width, layout.ascii);
        let text_pad = " ".repeat(layout.text_col_width.saturating_sub(fitted_text.width()));
        spans.push(Span::styled(fitted_text, row_style));
        let desc_budget = remaining - layout.text_col_width - 2;
        let fitted_desc = truncate_to_width(&description, desc_budget, layout.ascii);
        spans.push(Span::styled(
            format!("{text_pad}  {fitted_desc}"),
            row_style,
        ));
    }
    Line::from(spans)
}

fn format_source_tag(tag: &'static str, nerd: bool) -> &'static str {
    if !nerd {
        return tag;
    }
    match tag {
        "[cmd]" => "\u{f120}",
        "[skill]" => "\u{f0e7}",
        "[file]" => "\u{f15b}",
        other => other,
    }
}
