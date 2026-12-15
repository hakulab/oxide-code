//! Rendering for the concurrent multi-turn Side Chat pane.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::input::{CursorLayout, place_input_cursor};
use super::transcript::{EntriesView, render_entries};
use super::{bordered_block, render_divider};
use crate::app::{App, SideChatState};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_to_width, wrap_lines, wrap_raw_line_ranges};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

const SIDE_COMPOSER_MAX_ROWS: u16 = 3;
const SIDE_HEADER_HINT_WIDE: &str = "Alt+S switch, Esc main";
const SIDE_HEADER_HINT_NARROW: &str = "Alt+S switch, Esc hide";

#[derive(Clone, Copy)]
pub(super) struct SideChatRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) side: &'a SideChatState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
    pub(super) wide: bool,
}

pub(super) fn render_side_chat(
    view: SideChatRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let app = view.app;
    let side = view.side;
    let config = view.config;
    let ctx = RenderCtx {
        width: area.width,
        ..view.render
    };

    hits.push(area, HitTarget::SideChatPane);

    let ascii = config.glyphs.is_ascii();
    let focused = side.focused && app.overlay().is_none();
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };
    let block = bordered_block(Borders::ALL, true, border_style, ascii, 1);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let composer_h = compute_side_composer_height(
        side.input(),
        &config.input.prompt,
        inner.width,
        inner.height,
    );

    if inner.height >= composer_h + 4 {
        let [
            header_area,
            top_div,
            transcript_area,
            bottom_div,
            composer_area,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(composer_h),
        ])
        .areas(inner);

        render_side_header(view, ctx, focused, frame, header_area);
        render_divider(frame, top_div, border_style, ascii, None);
        render_side_transcript(app, side, ctx, config, frame, transcript_area, hits);
        render_divider(frame, bottom_div, border_style, ascii, None);
        render_side_composer(side, ctx, config, focused, frame, composer_area);
    } else if inner.height >= 3 {
        let [header_area, transcript_area, composer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        render_side_header(view, ctx, focused, frame, header_area);
        render_side_transcript(app, side, ctx, config, frame, transcript_area, hits);
        render_side_composer(side, ctx, config, focused, frame, composer_area);
    } else {
        let [header_area, composer_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);

        render_side_header(view, ctx, focused, frame, header_area);
        if composer_area.height > 0 {
            render_side_composer(side, ctx, config, focused, frame, composer_area);
        }
    }
}

fn compute_side_composer_height(
    input: &str,
    prompt: &str,
    content_width: u16,
    inner_height: u16,
) -> u16 {
    let max_rows = SIDE_COMPOSER_MAX_ROWS.min(inner_height.saturating_sub(2).max(1));
    let width = usize::from(content_width);
    let prompt_pad = " ".repeat(prompt.width());
    let visual_lines: usize = input
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx == 0 {
                prompt
            } else {
                prompt_pad.as_str()
            };
            let prefixed = format!("{prefix}{line}");
            wrap_raw_line_ranges(&prefixed, width).len()
        })
        .sum();
    u16::try_from(visual_lines)
        .unwrap_or(max_rows)
        .clamp(1, max_rows)
}

fn render_side_header(
    view: SideChatRenderCtx<'_>,
    ctx: RenderCtx<'_>,
    focused: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }

    let app = view.app;
    let side = view.side;
    let config = view.config;
    let hint = if view.wide {
        SIDE_HEADER_HINT_WIDE
    } else {
        SIDE_HEADER_HINT_NARROW
    };
    let ascii = config.glyphs.is_ascii();
    let title_style = if focused {
        ctx.theme.overlay.title
    } else {
        ctx.theme.chrome.muted
    };
    let spinner_prefix = side.streaming.then(|| {
        let spinner = config.glyphs.spinner_frame(app.spinner_tick());
        format!("{spinner} ")
    });
    let prefix_w = spinner_prefix.as_deref().map_or(0, UnicodeWidthStr::width);
    let trimmed = side.title.trim();
    let title_text = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("side chat") {
        "Side chat".to_owned()
    } else if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("side:"))
    {
        trimmed.to_owned()
    } else {
        format!("Side: {trimmed}")
    };
    let hint_w = hint.width();

    let mut spans = Vec::new();
    if let Some(prefix) = spinner_prefix {
        spans.push(Span::styled(prefix, ctx.theme.tool.running));
    }

    let remaining = width.saturating_sub(prefix_w);
    if remaining > hint_w + 6 {
        let title_budget = remaining - hint_w - 2;
        let fitted_title = truncate_to_width(&title_text, title_budget, ascii);
        let gap = remaining.saturating_sub(fitted_title.width() + hint_w);
        spans.push(Span::styled(fitted_title, title_style));
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(hint, ctx.theme.chrome.muted));
    } else {
        let fitted_title = truncate_to_width(&title_text, remaining, ascii);
        spans.push(Span::styled(fitted_title, title_style));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_side_transcript(
    app: &App,
    side: &SideChatState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    _ = render_entries(
        EntriesView {
            entries: &side.entries,
            hidden_turns: 0,
            scroll: side.scroll,
            viewport_height: &side.viewport_height,
            markdown_caches: side.markdown_caches(),
            spinner_tick: app.spinner_tick(),
            pane_target: HitTarget::SideChatPane,
        },
        ctx,
        config,
        frame,
        area,
        hits,
    );
}

fn render_side_composer(
    side: &SideChatState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    focused: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let prompt = &config.input.prompt;
    let prompt_style = if focused {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };
    let prompt_width = u16::try_from(prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));

    let mut raw_lines = Vec::new();
    if side.input().is_empty() {
        let placeholder = if side.streaming {
            "Thinking..."
        } else {
            "Ask a side question..."
        };
        raw_lines.push(Line::from(vec![
            Span::styled(prompt.clone(), prompt_style),
            Span::styled(placeholder.to_owned(), ctx.theme.chrome.muted),
        ]));
    } else {
        raw_lines.extend(side.input().split('\n').enumerate().map(|(idx, line)| {
            let prefix = if idx == 0 {
                Span::styled(prompt.clone(), prompt_style)
            } else {
                Span::raw(continuation_pad.clone())
            };
            Line::from(vec![
                prefix,
                Span::styled(line.to_owned(), ctx.theme.message.user_body),
            ])
        }));
    }

    let wrapped = wrap_lines(&raw_lines, usize::from(area.width));
    frame.render_widget(Paragraph::new(wrapped), area);

    if focused && area.width > 0 && area.height > 0 {
        let layout = CursorLayout {
            input: side.input(),
            raw_cursor: side.cursor(),
            prompt,
            continuation_pad: &continuation_pad,
            prompt_width,
            chip_rows: 0,
            content_area: area,
        };
        place_input_cursor(&layout, frame);
    }
}
