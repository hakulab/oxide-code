//! Non-blocking completion popup rendering for slash commands, skills, and file triggers.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::{bordered_block, inset_horizontal, visible_window};
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

/// Maximum visible candidate rows in the non-blocking completion popup.
pub(super) const MAX_COMPLETION_ROWS: usize = 8;

struct CompletionRowLayout {
    tag_col_width: usize,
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
    let block = bordered_block(Borders::TOP, false, ctx.theme.chrome.border, ascii, 0);
    let inner = inset_horizontal(block.inner(area), config.layout.padding_x);
    frame.render_widget(block, area);
    let range = visible_window(
        trigger.candidates.len(),
        trigger.selected,
        MAX_COMPLETION_ROWS,
    );
    let start = range.start;
    let visible = &trigger.candidates[range];
    let show_source_tag = trigger.candidates.first().is_some_and(|first| {
        trigger
            .candidates
            .iter()
            .any(|candidate| candidate.source_tag != first.source_tag)
    });
    let nerd = config.glyphs.is_nerd();
    let layout = CompletionRowLayout {
        tag_col_width: if show_source_tag {
            visible
                .iter()
                .map(|candidate| format_source_tag(candidate.source_tag, nerd).width())
                .max()
                .unwrap_or(0)
        } else {
            0
        },
        text_col_width: visible
            .iter()
            .map(|candidate| candidate.insert_text.width())
            .max()
            .unwrap_or(0),
        inner_width: usize::from(inner.width),
        show_source_tag,
        nerd,
        ascii,
    };

    let lines: Vec<Line<'static>> = visible
        .iter()
        .enumerate()
        .map(|(offset, candidate)| {
            if offset < usize::from(inner.height) {
                let y = inner
                    .y
                    .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
                hits.push(
                    Rect::new(inner.x, y, inner.width, 1),
                    HitTarget::CompletionRow(start + offset),
                );
            }
            let is_selected = start + offset == trigger.selected;
            let row_style = if is_selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.chrome.muted
            };
            fit_completion_row(candidate, is_selected, row_style, &layout)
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
    let marker = if is_selected { "> " } else { "  " };
    let display_tag = layout
        .show_source_tag
        .then(|| format_source_tag(candidate.source_tag, layout.nerd));
    let prefix_width = if layout.show_source_tag {
        2 + layout.tag_col_width + 1
    } else {
        2
    };
    let full_desc_width = if candidate.description.is_empty() {
        0
    } else {
        layout
            .text_col_width
            .saturating_sub(candidate.insert_text.width())
            + 2
            + candidate.description.width()
    };
    let full_width = prefix_width + candidate.insert_text.width() + full_desc_width;

    if full_width <= layout.inner_width {
        let mut spans = vec![Span::styled(marker, row_style)];
        if let Some(tag) = display_tag {
            let tag_pad = " ".repeat(layout.tag_col_width.saturating_sub(tag.width()));
            spans.push(Span::styled(format!("{tag}{tag_pad} "), row_style));
        }
        spans.push(Span::styled(candidate.insert_text.clone(), row_style));
        if !candidate.description.is_empty() {
            let text_pad = " ".repeat(
                layout
                    .text_col_width
                    .saturating_sub(candidate.insert_text.width()),
            );
            spans.push(Span::styled(
                format!("{text_pad}  {}", candidate.description),
                row_style,
            ));
        }
        return Line::from(spans);
    }

    if layout.inner_width == 0 {
        return Line::default();
    }
    if prefix_width >= layout.inner_width {
        let raw = display_tag.map_or_else(|| marker.to_owned(), |tag| format!("{marker}{tag}"));
        let compact = truncate_to_width(&raw, layout.inner_width, layout.ascii);
        return Line::from(Span::styled(compact, row_style));
    }

    let remaining = layout.inner_width - prefix_width;
    let mut spans = vec![Span::styled(marker, row_style)];
    if let Some(tag) = display_tag {
        let tag_pad = " ".repeat(layout.tag_col_width.saturating_sub(tag.width()));
        spans.push(Span::styled(format!("{tag}{tag_pad} "), row_style));
    }
    if candidate.description.is_empty() || layout.text_col_width + 2 >= remaining {
        let fitted_text = truncate_to_width(&candidate.insert_text, remaining, layout.ascii);
        spans.push(Span::styled(fitted_text, row_style));
    } else {
        spans.push(Span::styled(candidate.insert_text.clone(), row_style));
        let text_pad = " ".repeat(
            layout
                .text_col_width
                .saturating_sub(candidate.insert_text.width()),
        );
        let desc_budget = remaining - layout.text_col_width - 2;
        let fitted_desc = truncate_to_width(&candidate.description, desc_budget, layout.ascii);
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
