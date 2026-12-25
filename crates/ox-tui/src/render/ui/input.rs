//! Multi-line input box layout, rendering, and cursor placement.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::primitives::{bordered_block, format_session_mode_badge};
use crate::app::{App, FocusTarget, NormalFocus};
use crate::input::tokens::InlineTokenSpan;
use crate::input::trigger::{ShellPrefix, parse_shell_prefix};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{wrap_lines, wrap_raw_line_ranges};
use crate::style::config::{InputBorderStyle, TuiConfig, TuiInputConfig};
use crate::style::theme::RenderCtx;

pub(super) struct CursorLayout<'a> {
    pub(super) input: &'a str,
    pub(super) raw_cursor: usize,
    pub(super) prompt: &'a str,
    pub(super) continuation_pad: &'a str,
    pub(super) prompt_width: u16,
    pub(super) content_area: Rect,
}

#[derive(Clone, Copy)]
pub(super) struct PromptInputStyles {
    pub(super) prompt: Style,
    pub(super) body: Style,
    pub(super) placeholder: Style,
    pub(super) attachment_token: Style,
}

impl PromptInputStyles {
    pub(super) fn from_theme(ctx: RenderCtx<'_>, prompt: Style) -> Self {
        let mut attachment_token = ctx.theme.message.user_prefix;
        if let Some(bg) = ctx.theme.markdown.inline_code.bg {
            attachment_token = attachment_token.bg(bg);
        }
        Self {
            prompt,
            body: ctx.theme.message.user_body,
            placeholder: ctx.theme.chrome.muted,
            attachment_token,
        }
    }
}

pub(super) fn count_prompted_visual_lines(
    input: &str,
    prompt: &str,
    content_width: usize,
) -> usize {
    let prompt_pad = " ".repeat(prompt.width());
    input
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx == 0 {
                prompt
            } else {
                prompt_pad.as_str()
            };
            let sanitized = crate::sanitize_body_line(line);
            let prefixed = format!("{prefix}{sanitized}");
            wrap_raw_line_ranges(&prefixed, content_width).len()
        })
        .sum()
}

pub(super) fn build_prompted_input_lines(
    input: &str,
    prompt: &str,
    continuation_pad: &str,
    placeholder: &str,
    inline_tokens: &[InlineTokenSpan],
    styles: PromptInputStyles,
) -> Vec<Line<'static>> {
    if input.is_empty() {
        return vec![Line::from(vec![
            Span::styled(prompt.to_owned(), styles.prompt),
            Span::styled(placeholder.to_owned(), styles.placeholder),
        ])];
    }

    let mut lines = Vec::new();
    let mut line_byte_start = 0usize;
    for (idx, line) in input.split('\n').enumerate() {
        let line_byte_end = line_byte_start + line.len();
        let prefix = if idx == 0 {
            Span::styled(prompt.to_owned(), styles.prompt)
        } else {
            Span::raw(continuation_pad.to_owned())
        };

        let mut spans = vec![prefix];
        let mut pos = line_byte_start;
        for token in inline_tokens {
            if token.end <= line_byte_start {
                continue;
            }
            if token.start >= line_byte_end {
                break;
            }
            let tok_start = token.start.max(line_byte_start);
            let tok_end = token.end.min(line_byte_end);
            if tok_start > pos {
                spans.push(Span::styled(
                    crate::sanitize_body_line(&input[pos..tok_start]).into_owned(),
                    styles.body,
                ));
            }
            if tok_end > tok_start {
                spans.push(Span::styled(
                    crate::sanitize_body_line(&input[tok_start..tok_end]).into_owned(),
                    styles.attachment_token,
                ));
            }
            pos = tok_end;
        }
        if pos < line_byte_end {
            spans.push(Span::styled(
                crate::sanitize_body_line(&input[pos..line_byte_end]).into_owned(),
                styles.body,
            ));
        }

        lines.push(Line::from(spans));
        line_byte_start = line_byte_end + 1;
    }
    lines
}

struct InputPromptBody<'a> {
    prompt: Cow<'a, str>,
    body: &'a str,
    body_offset: usize,
    shell: Option<ShellPrefix<'a>>,
}

struct ComposerChrome<'a> {
    prompt: Cow<'a, str>,
    body: &'a str,
    body_offset: usize,
    placeholder: &'a str,
    border_style: Style,
    prompt_style: Style,
    shell_badge: Option<(&'static str, Style)>,
}

fn resolve_input_prompt_and_body<'a>(
    input: &'a str,
    cfg: &'a TuiInputConfig,
) -> InputPromptBody<'a> {
    if let Some(shell) = parse_shell_prefix(input, cfg.triggers) {
        let trigger = cfg.triggers.shell;
        let prompt = if shell.doubled {
            Cow::Owned(format!("{trigger}{trigger} "))
        } else {
            Cow::Owned(format!("{trigger} "))
        };
        return InputPromptBody {
            prompt,
            body: shell.body,
            body_offset: shell.body_offset,
            shell: Some(shell),
        };
    }
    InputPromptBody {
        prompt: Cow::Borrowed(cfg.prompt.as_str()),
        body: input,
        body_offset: 0,
        shell: None,
    }
}

fn resolve_composer_chrome<'a>(
    app: &'a App,
    ctx: RenderCtx<'_>,
    config: &'a TuiConfig,
) -> ComposerChrome<'a> {
    let cfg = &config.input;
    let ascii = config.glyphs.is_ascii();
    let composer_focused = app.focus_target() == FocusTarget::Normal(NormalFocus::Composer);
    let active_chrome = !app.is_busy() && composer_focused;
    let resolved = resolve_input_prompt_and_body(app.input(), cfg);

    if let Some(shell) = resolved.shell {
        let accent = if shell.inject {
            ctx.theme.tool.running
        } else {
            ctx.theme.overlay.title
        };
        let (border_style, prompt_style, badge_style) = if active_chrome {
            (
                accent,
                accent.add_modifier(Modifier::BOLD),
                accent.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            )
        } else {
            (
                accent.add_modifier(Modifier::DIM),
                accent.add_modifier(Modifier::DIM),
                accent.add_modifier(Modifier::BOLD | Modifier::REVERSED | Modifier::DIM),
            )
        };
        let badge_label = if shell.inject {
            " SHELL "
        } else if ascii {
            " SHELL | LOCAL "
        } else {
            " SHELL · LOCAL "
        };
        let placeholder = if app.is_busy() {
            "Working..."
        } else if shell.inject {
            "Run shell command (output added to context)..."
        } else {
            "Run local shell command (not added to context)..."
        };
        return ComposerChrome {
            prompt: resolved.prompt,
            body: resolved.body,
            body_offset: resolved.body_offset,
            placeholder,
            border_style,
            prompt_style,
            shell_badge: Some((badge_label, badge_style)),
        };
    }

    let border_style = if active_chrome {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };
    let prompt_style = if active_chrome {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };
    let placeholder = if app.is_busy() {
        "Working..."
    } else {
        cfg.placeholder.as_str()
    };
    ComposerChrome {
        prompt: resolved.prompt,
        body: resolved.body,
        body_offset: resolved.body_offset,
        placeholder,
        border_style,
        prompt_style,
        shell_badge: None,
    }
}

pub(super) fn compute_input_height(input: &str, cfg: &TuiInputConfig, area_width: u16) -> u16 {
    let min_rows = cfg.min_height.max(1);
    let max_rows = cfg.max_height.max(min_rows);
    let content_width = input_content_width(cfg, area_width);
    let resolved = resolve_input_prompt_and_body(input, cfg);
    let visual_lines = count_prompted_visual_lines(resolved.body, &resolved.prompt, content_width);
    let content_lines = u16::try_from(visual_lines)
        .unwrap_or(max_rows)
        .clamp(min_rows, max_rows);
    let border_rows = match cfg.border {
        InputBorderStyle::TopBottom | InputBorderStyle::Rounded => 2,
        InputBorderStyle::None => 0,
    };
    content_lines.saturating_add(border_rows)
}

fn input_content_width(cfg: &TuiInputConfig, area_width: u16) -> usize {
    let border_chrome = match cfg.border {
        InputBorderStyle::Rounded => 4,
        InputBorderStyle::TopBottom | InputBorderStyle::None => 0,
    };
    usize::from(area_width.saturating_sub(border_chrome))
}

pub(super) fn render_input(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cfg = &config.input;
    let ascii = config.glyphs.is_ascii();
    let composer_focused = app.focus_target() == FocusTarget::Normal(NormalFocus::Composer);
    let chrome = resolve_composer_chrome(app, ctx, config);

    let mode_badge = app
        .visible_session_mode()
        .map(|mode| format_session_mode_badge(mode, ctx, ascii));
    let content_area = render_input_border(
        cfg.border,
        chrome.border_style,
        chrome.shell_badge,
        mode_badge,
        ascii,
        frame,
        area,
        hits,
    );
    hits.push_selectable(content_area);

    let (lines, scroll_y, cursor_pos) =
        build_input_lines_and_scroll(app, ctx, &chrome, content_area);
    let visible_lines: Vec<Line<'static>> = lines
        .into_iter()
        .skip(scroll_y)
        .take(usize::from(content_area.height))
        .collect();
    frame.render_widget(Paragraph::new(visible_lines), content_area);

    if composer_focused && content_area.width > 0 && content_area.height > 0 {
        place_input_cursor(content_area, cursor_pos.0, cursor_pos.1, scroll_y, frame);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal border renderer takes left/right badges alongside layout and frame state"
)]
fn render_input_border(
    border: InputBorderStyle,
    border_style: Style,
    shell_badge: Option<(&'static str, Style)>,
    mode_badge: Option<(&'static str, Style)>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> Rect {
    let (mut block, left_inset, avail) = match border {
        InputBorderStyle::TopBottom => (
            bordered_block(
                Borders::TOP | Borders::BOTTOM,
                false,
                border_style,
                ascii,
                0,
            ),
            0usize,
            usize::from(area.width),
        ),
        InputBorderStyle::Rounded => (
            bordered_block(Borders::ALL, true, border_style, ascii, 1),
            1usize,
            usize::from(area.width.saturating_sub(2)),
        ),
        InputBorderStyle::None => return area,
    };
    if let Some((label, style)) = shell_badge {
        block = block.title_top(Line::from(Span::styled(label, style)).left_aligned());
    }
    if let Some((label, style)) = mode_badge {
        block = block.title_top(Line::from(Span::styled(label, style)).right_aligned());
        if area.height > 0 && avail > 0 {
            let pill_w = label.width().min(avail);
            let col_offset = left_inset + avail.saturating_sub(pill_w);
            hits.push_row_span(area, 0, col_offset, pill_w, HitTarget::SessionModeBadge);
        }
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn build_input_lines_and_scroll(
    app: &App,
    ctx: RenderCtx<'_>,
    chrome: &ComposerChrome<'_>,
    content_area: Rect,
) -> (Vec<Line<'static>>, usize, (usize, usize)) {
    let prompt_width = u16::try_from(chrome.prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));
    let content_width = usize::from(content_area.width);

    let layout = CursorLayout {
        input: chrome.body,
        raw_cursor: app.cursor().saturating_sub(chrome.body_offset),
        prompt: &chrome.prompt,
        continuation_pad: &continuation_pad,
        prompt_width,
        content_area,
    };
    let (cursor_row, cursor_col) = compute_input_cursor(&layout);
    let scroll_y = if content_area.width > 0 && content_area.height > 0 {
        compute_vertical_scroll(cursor_row, content_area.height)
    } else {
        0
    };

    let inline_tokens: Vec<InlineTokenSpan> = if chrome.body_offset == 0 {
        app.inline_token_spans()
    } else {
        app.inline_token_spans()
            .into_iter()
            .filter(|tok| tok.end > chrome.body_offset)
            .map(|tok| InlineTokenSpan {
                start: tok.start.saturating_sub(chrome.body_offset),
                end: tok.end - chrome.body_offset,
            })
            .collect()
    };
    let raw_input_lines = build_prompted_input_lines(
        chrome.body,
        &chrome.prompt,
        &continuation_pad,
        chrome.placeholder,
        &inline_tokens,
        PromptInputStyles::from_theme(ctx, chrome.prompt_style),
    );

    let lines = wrap_lines(&raw_input_lines, content_width);
    (lines, scroll_y, (cursor_row, cursor_col))
}

pub(super) fn compute_input_cursor(layout: &CursorLayout<'_>) -> (usize, usize) {
    let content_width = usize::from(layout.content_area.width);
    if content_width == 0 {
        return (0, 0);
    }
    let cursor = layout.raw_cursor.min(layout.input.len());
    let mut cursor_row = 0usize;
    let mut cursor_col = usize::from(layout.prompt_width);
    let mut line_byte_start = 0usize;

    for (idx, full_line) in layout.input.split('\n').enumerate() {
        let line_prefix = if idx == 0 {
            layout.prompt
        } else {
            layout.continuation_pad
        };
        let sanitized = crate::sanitize_body_line(full_line);
        let prefixed = format!("{line_prefix}{sanitized}");
        let ranges = wrap_raw_line_ranges(&prefixed, content_width);
        let line_byte_end = line_byte_start + full_line.len();
        if cursor <= line_byte_end {
            let raw_offset = full_line.floor_char_boundary(cursor - line_byte_start);
            let sanitized_prefix_len = crate::sanitize_body_line(&full_line[..raw_offset])
                .len()
                .min(sanitized.len());
            let target = prefixed.floor_char_boundary(line_prefix.len() + sanitized_prefix_len);
            if let Some((row_offset, &(start, _))) = ranges
                .iter()
                .enumerate()
                .find(|&(_, &(_, end))| target <= end)
            {
                cursor_row += row_offset;
                cursor_col = prefixed[start..target.max(start)].width();
            } else if let Some(&(start, _)) = ranges.last() {
                cursor_row += ranges.len().saturating_sub(1);
                cursor_col = prefixed[start..target.max(start)].width();
            }
            break;
        }
        cursor_row += ranges.len();
        line_byte_start = line_byte_end + 1;
    }
    (cursor_row, cursor_col)
}

pub(super) const fn compute_vertical_scroll(cursor_row: usize, viewport_height: u16) -> usize {
    cursor_row.saturating_sub(viewport_height.saturating_sub(1) as usize)
}

pub(super) fn place_input_cursor(
    content_area: Rect,
    cursor_row: usize,
    cursor_col: usize,
    scroll_y: usize,
    frame: &mut Frame,
) {
    let max_x = content_area
        .x
        .saturating_add(content_area.width.saturating_sub(1));
    let max_y = content_area
        .y
        .saturating_add(content_area.height.saturating_sub(1));
    let cursor_x = content_area
        .x
        .saturating_add(u16::try_from(cursor_col).unwrap_or(u16::MAX))
        .min(max_x);
    let visible_row = cursor_row.saturating_sub(scroll_y);
    let cursor_y = content_area
        .y
        .saturating_add(u16::try_from(visible_row).unwrap_or(u16::MAX))
        .min(max_y);
    frame.set_cursor_position(Position::new(cursor_x, cursor_y));
}
