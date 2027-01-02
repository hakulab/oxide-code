//! Multi-line input box layout, rendering, and cursor placement.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::primitives::{bordered_block, format_session_mode_badge};
use crate::app::{App, FocusTarget, NormalFocus, SessionTarget, TaskState};
use crate::input::tokens::InlineTokenSpan;
use crate::input::trigger::{ShellPrefix, parse_shell_prefix};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_to_width, wrap_lines, wrap_raw_line_ranges};
use crate::style::config::{InputBorderStyle, TuiConfig, TuiInputConfig};
use crate::style::theme::RenderCtx;

#[derive(Clone, Copy)]
pub(super) struct PromptedInput<'a> {
    pub(super) input: &'a str,
    pub(super) raw_cursor: usize,
    pub(super) prompt: &'a str,
    pub(super) placeholder: &'a str,
    pub(super) ghost_suffix: Option<&'a str>,
    pub(super) inline_tokens: &'a [InlineTokenSpan],
    pub(super) prompt_style: Style,
    pub(super) focused: bool,
    pub(super) ascii: bool,
}

struct CursorLayout<'a> {
    input: &'a str,
    raw_cursor: usize,
    prompt: &'a str,
    continuation_pad: &'a str,
    prompt_width: u16,
    content_area: Rect,
}

#[derive(Clone, Copy)]
struct PromptInputStyles {
    prompt: Style,
    body: Style,
    placeholder: Style,
    attachment_token: Style,
}

impl PromptInputStyles {
    fn from_theme(ctx: RenderCtx<'_>, prompt: Style) -> Self {
        Self {
            prompt,
            body: ctx.theme.message.user_body,
            placeholder: ctx.theme.chrome.muted,
            attachment_token: ctx.theme.attachment_chip_style(),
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

pub(super) fn render_prompted_input(
    spec: PromptedInput<'_>,
    ctx: RenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
) {
    let prompt_width = u16::try_from(spec.prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));

    let layout = CursorLayout {
        input: spec.input,
        raw_cursor: spec.raw_cursor,
        prompt: spec.prompt,
        continuation_pad: &continuation_pad,
        prompt_width,
        content_area: area,
    };
    let (cursor_row, cursor_col) = compute_input_cursor(&layout);
    let scroll_y = if area.width > 0 && area.height > 0 {
        compute_vertical_scroll(cursor_row, area.height)
    } else {
        0
    };

    let styles = PromptInputStyles::from_theme(ctx, spec.prompt_style);
    let raw_lines = build_prompted_input_lines(
        spec.input,
        spec.prompt,
        &continuation_pad,
        spec.placeholder,
        spec.inline_tokens,
        styles,
    );
    let wrapped = wrap_lines(&raw_lines, usize::from(area.width));
    let mut visible: Vec<Line<'static>> = wrapped
        .into_iter()
        .skip(scroll_y)
        .take(usize::from(area.height))
        .collect();
    if spec.focused
        && !spec.input.is_empty()
        && spec.raw_cursor == spec.input.len()
        && let Some(ghost) = spec.ghost_suffix
        && !ghost.is_empty()
        && area.width > 0
        && area.height > 0
    {
        let remaining = usize::from(area.width).saturating_sub(cursor_col);
        if remaining > 0 {
            let truncated = truncate_to_width(ghost, remaining, spec.ascii);
            if !truncated.is_empty()
                && let Some(last_line) = visible.last_mut()
            {
                let pad = cursor_col.saturating_sub(last_line.width());
                if pad > 0 {
                    last_line
                        .spans
                        .push(Span::styled(" ".repeat(pad), styles.body));
                }
                last_line
                    .spans
                    .push(Span::styled(truncated, styles.placeholder));
            }
        }
    }
    frame.render_widget(Paragraph::new(visible), area);

    if spec.focused && area.width > 0 && area.height > 0 {
        place_input_cursor(area, cursor_row, cursor_col, scroll_y, frame);
    }
}

fn build_prompted_input_lines(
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
    input: InputPromptBody<'a>,
    placeholder: Cow<'a, str>,
    border_style: Style,
    prompt_style: Style,
    shell_badge: Option<(&'static str, Style)>,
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
    let chrome = resolve_composer_chrome(app, ctx, config, composer_focused);

    let mode_badge = app
        .visible_session_mode()
        .map(|mode| format_session_mode_badge(mode, ctx, ascii));
    let content_area =
        render_input_border(cfg.border, &chrome, mode_badge, ascii, frame, area, hits);
    hits.push_selectable(content_area);

    let body_offset = chrome.input.body_offset;
    let inline_tokens: Vec<InlineTokenSpan> = if body_offset == 0 {
        app.inline_token_spans()
    } else {
        app.inline_token_spans()
            .into_iter()
            .filter(|tok| tok.end > body_offset)
            .map(|tok| InlineTokenSpan {
                start: tok.start.saturating_sub(body_offset),
                end: tok.end - body_offset,
            })
            .collect()
    };
    let ghost_suffix = if composer_focused && app.active_trigger().is_none() {
        app.ghost_suffix()
    } else {
        None
    };
    render_prompted_input(
        PromptedInput {
            input: chrome.input.body,
            raw_cursor: app.cursor().saturating_sub(body_offset),
            prompt: &chrome.input.prompt,
            placeholder: &chrome.placeholder,
            ghost_suffix,
            inline_tokens: &inline_tokens,
            prompt_style: chrome.prompt_style,
            focused: composer_focused,
            ascii,
        },
        ctx,
        frame,
        content_area,
    );
}

fn resolve_composer_chrome<'a>(
    app: &'a App,
    ctx: RenderCtx<'_>,
    config: &'a TuiConfig,
    composer_focused: bool,
) -> ComposerChrome<'a> {
    let cfg = &config.input;
    let ascii = config.glyphs.is_ascii();
    let active_chrome = !app.is_busy() && composer_focused;
    let input = resolve_input_prompt_and_body(app.input(), cfg);

    if let Some(shell) = input.shell {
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
            input,
            placeholder: Cow::Borrowed(placeholder),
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
    let placeholder = match app.focused_target() {
        SessionTarget::Subagent(name) => resolve_subagent_placeholder(app, name),
        SessionTarget::Root | SessionTarget::Attached(_) => {
            if app.is_busy() {
                Cow::Borrowed("Working...")
            } else {
                Cow::Borrowed(cfg.placeholder.as_str())
            }
        }
    };
    ComposerChrome {
        input,
        placeholder,
        border_style,
        prompt_style,
        shell_badge: None,
    }
}

fn resolve_subagent_placeholder(app: &App, name: &str) -> Cow<'static, str> {
    match app.subagent_task(name).map(|r| &r.state) {
        Some(TaskState::Completed) => Cow::Borrowed("Subagent completed (Esc to return to Root)"),
        Some(TaskState::Cancelled) => Cow::Borrowed("Subagent cancelled (Esc to return to Root)"),
        Some(TaskState::Failed(_)) => Cow::Borrowed("Subagent failed (Esc to return to Root)"),
        Some(TaskState::Waiting) => {
            if app.active_session().is_read_only() {
                Cow::Borrowed("Read-only (daemon subagent, Esc to return to Root)")
            } else {
                Cow::Owned(format!("Message {name}..."))
            }
        }
        Some(TaskState::Running(_)) => {
            if app.active_session().is_read_only() {
                Cow::Borrowed("Read-only (daemon subagent, Esc to return to Root)")
            } else {
                Cow::Owned(format!("Steer {name}..."))
            }
        }
        None => {
            if app.active_session().is_read_only() {
                Cow::Borrowed("Subagent completed (Esc to return to Root)")
            } else if app.is_busy() {
                Cow::Owned(format!("Steer {name}..."))
            } else {
                Cow::Owned(format!("Message {name}..."))
            }
        }
    }
}

fn render_input_border(
    border: InputBorderStyle,
    chrome: &ComposerChrome<'_>,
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
                chrome.border_style,
                ascii,
                0,
            ),
            0usize,
            usize::from(area.width),
        ),
        InputBorderStyle::Rounded => (
            bordered_block(Borders::ALL, true, chrome.border_style, ascii, 1),
            1usize,
            usize::from(area.width.saturating_sub(2)),
        ),
        InputBorderStyle::None => return area,
    };
    if let Some((label, style)) = chrome.shell_badge {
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

fn compute_input_cursor(layout: &CursorLayout<'_>) -> (usize, usize) {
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

const fn compute_vertical_scroll(cursor_row: usize, viewport_height: u16) -> usize {
    cursor_row.saturating_sub(viewport_height.saturating_sub(1) as usize)
}

fn place_input_cursor(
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
