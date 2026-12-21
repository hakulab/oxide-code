use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::{
    OVERLAY_HORIZONTAL_CHROME, OverlayChrome, format_overlay_title, overlay_block,
    scroll_position_indicator,
};
use crate::app::{App, TopScrollState};
use crate::input::inspector::{InspectorItem, InspectorState, InspectorStatus};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::ui::hint_bar::hint_separator;
use crate::render::wrapping::{truncate_to_width, wrap_lines, wrap_markdown_lines};
use crate::style::theme::RenderCtx;

#[derive(Clone, Copy)]
pub(super) struct InfoView<'a> {
    pub(super) title: &'a str,
    pub(super) body: &'a str,
    pub(super) streaming: bool,
    pub(super) scroll: &'a TopScrollState,
    pub(super) spinner: &'a str,
}

pub(super) fn render_info_overlay(
    view: InfoView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let lines = info_body_lines(
        view.body,
        view.streaming,
        view.spinner,
        content_width,
        ctx,
        ascii,
    );
    let sep = hint_separator(ascii);
    render_scrollable_overlay(
        ScrollableOverlay {
            title: view.title,
            lines,
            scroll: view.scroll,
            ctx,
            ascii,
        },
        |scrollable| {
            if view.streaming {
                if view.spinner.is_empty() {
                    format!("streaming...{sep}Esc cancel")
                } else {
                    format!("{} streaming...{sep}Esc cancel", view.spinner)
                }
            } else if view.body.is_empty() {
                "Esc close".to_owned()
            } else if !scrollable {
                format!("c copy{sep}Esc close")
            } else {
                let scroll_key = if ascii { "Up/Down" } else { "↑/↓" };
                format!("{scroll_key} scroll{sep}c copy{sep}Esc close")
            }
        },
        frame,
        area,
    );
}

pub(super) fn info_body_lines(
    body: &str,
    streaming: bool,
    spinner: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    if body.is_empty() {
        let placeholder = if streaming {
            if spinner.is_empty() {
                "Thinking...".to_owned()
            } else {
                format!("{spinner} Thinking...")
            }
        } else {
            String::new()
        };
        return vec![Line::from(Span::styled(
            placeholder,
            ctx.theme.chrome.muted,
        ))];
    }
    let width_opt = (content_width > 0).then_some(content_width);
    let md_opts = MarkdownOptions::new(ctx.theme)
        .base_style(ctx.theme.overlay.item)
        .width(width_opt)
        .ascii(ascii);
    let rendered = render_markdown(body, &md_opts);
    let wrapped = wrap_markdown_lines(&rendered, usize::from(content_width));
    if wrapped.is_empty() {
        vec![Line::default()]
    } else {
        wrapped
    }
}

pub(super) struct RenderedInspector {
    pub(super) lines: Vec<Line<'static>>,
    row_spans: Vec<(usize, usize, usize)>,
}

pub(super) fn render_inspector_overlay(
    app: &App,
    state: &InspectorState,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let rendered =
        build_inspector_lines(app, state, ctx, chrome.spinner, chrome.ascii, content_width);
    let total_lines = rendered.lines.len();
    let visible_lines = usize::from(area.height.saturating_sub(2));
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);

    if state.follow_selection.replace(false)
        && visible_lines > 0
        && let Some(selected_idx) = state.selected_index()
        && let Some(&(_, start_line, end_line)) = rendered
            .row_spans
            .iter()
            .find(|(idx, _, _)| *idx == selected_idx)
    {
        let mut scroll = usize::from(state.scroll.offset().min(max_scroll_u16));
        if start_line < scroll {
            scroll = start_line;
        } else if end_line > scroll + visible_lines {
            if end_line - start_line <= visible_lines {
                scroll = end_line - visible_lines;
            } else {
                scroll = start_line;
            }
        }
        state
            .scroll
            .set_offset(u16::try_from(scroll.min(max_scroll)).unwrap_or(u16::MAX));
    }

    let footer = format_inspector_footer(state, chrome.ascii);
    render_scrollable_overlay(
        ScrollableOverlay {
            title: &state.title,
            lines: rendered.lines,
            scroll: &state.scroll,
            ctx,
            ascii: chrome.ascii,
        },
        |_scrollable| footer,
        frame,
        area,
    );

    if visible_lines > 0 && area.width > 2 {
        let clamped_scroll = usize::from(state.scroll.offset());
        let inner = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
        for (item_idx, header_line, _) in rendered.row_spans {
            if header_line >= clamped_scroll && header_line < clamped_scroll + visible_lines {
                let row_offset = header_line - clamped_scroll;
                hits.push_row_span(
                    inner,
                    row_offset,
                    0,
                    usize::from(inner.width),
                    HitTarget::OverlayListRow(item_idx),
                );
            }
        }
    }
}

fn format_inspector_footer(state: &InspectorState, ascii: bool) -> String {
    let sep = hint_separator(ascii);
    let mut parts: Vec<String> = Vec::new();
    if state.items.len() > 1 {
        let nav_key = if ascii { "Up/Down" } else { "↑/↓" };
        parts.push(format!("{nav_key} select"));
    }
    if let Some(selected) = state.selected_item() {
        if !selected.details.is_empty() {
            let verb = if state.is_expanded(&selected.id) {
                "collapse"
            } else {
                "expand"
            };
            parts.push(format!("Enter {verb}"));
        }
        if selected.status != InspectorStatus::Pending {
            for action in &selected.actions {
                parts.push(format!("{} {}", action.key_label, action.label));
            }
        }
    }
    for action in &state.global_actions {
        if action.id == "copy" && state.items.is_empty() {
            continue;
        }
        parts.push(format!("{} {}", action.key_label, action.label));
    }
    parts.push("Esc close".to_owned());
    parts.join(sep)
}

struct ScrollableOverlay<'a> {
    title: &'a str,
    lines: Vec<Line<'static>>,
    scroll: &'a TopScrollState,
    ctx: RenderCtx<'a>,
    ascii: bool,
}

fn render_scrollable_overlay(
    overlay: ScrollableOverlay<'_>,
    footer_hint: impl FnOnce(bool) -> String,
    frame: &mut Frame,
    area: Rect,
) {
    let ScrollableOverlay {
        title,
        lines,
        scroll,
        ctx,
        ascii,
    } = overlay;
    let total_lines = lines.len();
    let visible_lines = usize::from(area.height.saturating_sub(2));
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let visible_u16 = u16::try_from(visible_lines).unwrap_or(u16::MAX);
    let clamped_scroll = scroll.record_viewport(visible_u16, max_scroll_u16);
    let scrollable = total_lines > visible_lines;

    let border_budget = usize::from(area.width.saturating_sub(2));
    let block_title = format_overlay_title(title, "", border_budget, ascii);
    let mut block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);

    let hint_body = footer_hint(scrollable);
    let hint = (!hint_body.is_empty()).then(|| format!(" {hint_body} "));
    if scrollable && visible_lines > 0 {
        let indicator = scroll_position_indicator(
            clamped_scroll,
            max_scroll_u16,
            visible_lines,
            total_lines,
            ascii,
        );
        let hint_budget = border_budget.saturating_sub(indicator.width());
        if let Some(hint) = hint.as_deref()
            && hint_budget >= 4
        {
            block = block.title_bottom(Line::from(Span::styled(
                truncate_to_width(hint, hint_budget, ascii),
                ctx.theme.chrome.muted,
            )));
        }
        if indicator.width() <= border_budget {
            block = block.title_bottom(
                Line::from(Span::styled(indicator, ctx.theme.chrome.muted)).right_aligned(),
            );
        }
    } else if let Some(hint) = hint.as_deref()
        && border_budget > 0
    {
        block = block.title_bottom(Line::from(Span::styled(
            truncate_to_width(hint, border_budget, ascii),
            ctx.theme.chrome.muted,
        )));
    }

    let widget = Paragraph::new(lines)
        .scroll((clamped_scroll, 0))
        .block(block);
    frame.render_widget(widget, area);
}

pub(super) struct StatusRow<'a> {
    pub(super) indent: &'a str,
    pub(super) icon: &'a str,
    pub(super) icon_style: Style,
    pub(super) name: &'a str,
    pub(super) name_style: Style,
    pub(super) version: Option<&'a str>,
    pub(super) detail: &'a str,
    pub(super) detail_style: Style,
}

struct StatusGlyphs<'a> {
    ok: &'a str,
    error: &'a str,
    pending: &'a str,
    warn: &'a str,
    inactive: &'a str,
    ascii: bool,
}

pub(super) fn build_inspector_lines(
    app: &App,
    state: &InspectorState,
    ctx: RenderCtx<'_>,
    spinner: &str,
    ascii: bool,
    content_width: u16,
) -> RenderedInspector {
    let cfg_glyphs = &app.tui_config().glyphs;
    let pending_fallback = if ascii { "~" } else { "↻" };
    let glyphs = StatusGlyphs {
        ok: cfg_glyphs.tool_ok.as_str(),
        error: cfg_glyphs.tool_error.as_str(),
        pending: if spinner.is_empty() {
            pending_fallback
        } else {
            spinner
        },
        warn: if ascii { "!" } else { "⚠" },
        inactive: if ascii { "*" } else { "·" },
        ascii,
    };
    let max_w = usize::from(content_width);
    let mut lines = Vec::new();
    let mut row_spans = Vec::new();

    if let Some((banner_status, banner_text)) = &state.banner {
        let (icon, icon_style) = inspector_status_icon(*banner_status, &glyphs, ctx);
        lines.push(fit_status_row(
            &StatusRow {
                indent: "",
                icon,
                icon_style,
                name: banner_text,
                name_style: ctx.theme.overlay.title,
                version: None,
                detail: "",
                detail_style: ctx.theme.chrome.muted,
            },
            max_w,
            ascii,
        ));
    }

    if state.items.is_empty() {
        if state.banner.is_none() {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&state.empty_label, max_w, ascii),
                ctx.theme.chrome.muted,
            )));
        }
        return RenderedInspector { lines, row_spans };
    }

    let selected_idx = state.selected_index();
    for (idx, item) in state.items.iter().enumerate() {
        let is_selected = selected_idx == Some(idx);
        let is_expanded = !item.details.is_empty() && state.is_expanded(&item.id);
        let start_line = lines.len();
        lines.push(render_inspector_item_row(
            item,
            is_selected,
            is_expanded,
            &glyphs,
            ctx,
            max_w,
        ));
        if is_expanded {
            push_inspector_detail_lines(item, ctx, max_w, ascii, &mut lines);
        }
        row_spans.push((idx, start_line, lines.len()));
    }

    RenderedInspector { lines, row_spans }
}

fn inspector_status_icon<'a>(
    status: InspectorStatus,
    glyphs: &'a StatusGlyphs<'a>,
    ctx: RenderCtx<'_>,
) -> (&'a str, Style) {
    match status {
        InspectorStatus::Ok => (glyphs.ok, ctx.theme.tool.ok),
        InspectorStatus::Warn => (glyphs.warn, ctx.theme.tool.running),
        InspectorStatus::Error => (glyphs.error, ctx.theme.tool.error),
        InspectorStatus::Inactive => (glyphs.inactive, ctx.theme.chrome.muted),
        InspectorStatus::Pending => (glyphs.pending, ctx.theme.tool.running),
    }
}

fn render_inspector_item_row(
    item: &InspectorItem,
    is_selected: bool,
    is_expanded: bool,
    glyphs: &StatusGlyphs<'_>,
    ctx: RenderCtx<'_>,
    max_w: usize,
) -> Line<'static> {
    let gutter = if is_selected {
        if glyphs.ascii { "> " } else { "› " }
    } else {
        "  "
    };
    let depth_indent = "  ".repeat(usize::from(item.depth));
    let chevron = if item.details.is_empty() {
        "  "
    } else if is_expanded {
        if glyphs.ascii { "v " } else { "▾ " }
    } else if glyphs.ascii {
        "> "
    } else {
        "▸ "
    };
    let indent = format!("{gutter}{depth_indent}{chevron}");
    let (icon, icon_style) = inspector_status_icon(item.status, glyphs, ctx);

    let (name_style, detail_style) = if is_selected {
        (ctx.theme.overlay.selected, ctx.theme.overlay.selected)
    } else {
        match item.status {
            InspectorStatus::Error => (ctx.theme.tool.error, ctx.theme.tool.error),
            InspectorStatus::Pending => (ctx.theme.overlay.title, ctx.theme.tool.running),
            InspectorStatus::Warn if item.depth > 0 => {
                (ctx.theme.tool.running, ctx.theme.chrome.muted)
            }
            InspectorStatus::Inactive => (ctx.theme.overlay.item, ctx.theme.chrome.muted),
            InspectorStatus::Ok | InspectorStatus::Warn => {
                let name = if item.depth == 0 {
                    ctx.theme.overlay.title
                } else {
                    ctx.theme.overlay.item
                };
                (name, ctx.theme.chrome.muted)
            }
        }
    };

    fit_status_row(
        &StatusRow {
            indent: &indent,
            icon,
            icon_style,
            name: &item.name,
            name_style,
            version: item.tag.as_deref(),
            detail: &item.summary,
            detail_style,
        },
        max_w,
        glyphs.ascii,
    )
}

fn push_inspector_detail_lines(
    item: &InspectorItem,
    ctx: RenderCtx<'_>,
    max_w: usize,
    ascii: bool,
    lines: &mut Vec<Line<'static>>,
) {
    let guide_indent = format!("    {}", "  ".repeat(usize::from(item.depth)));
    let guide = if ascii { "| " } else { "│ " };
    let prefix_w = guide_indent.width() + guide.width();
    let body_width = max_w.saturating_sub(prefix_w).max(1);
    let text_style = match item.status {
        InspectorStatus::Error => ctx.theme.tool.error,
        InspectorStatus::Warn => ctx.theme.overlay.item,
        InspectorStatus::Ok | InspectorStatus::Inactive | InspectorStatus::Pending => {
            ctx.theme.chrome.muted
        }
    };

    let raw_lines: Vec<Line<'static>> = item
        .details
        .iter()
        .map(|detail| {
            Line::from(Span::styled(
                crate::sanitize_body_line(detail).into_owned(),
                text_style,
            ))
        })
        .collect();
    let wrapped = wrap_lines(&raw_lines, body_width);
    for wrapped_line in wrapped {
        let mut spans = vec![
            Span::raw(guide_indent.clone()),
            Span::styled(guide, ctx.theme.chrome.muted),
        ];
        spans.extend(wrapped_line.spans);
        lines.push(Line::from(spans));
    }
}

pub(super) fn fit_status_row(row: &StatusRow<'_>, max_width: usize, ascii: bool) -> Line<'static> {
    if max_width == 0 {
        return Line::default();
    }
    let mut spans = Vec::new();
    let mut remaining = max_width;

    if !row.indent.is_empty() {
        let indent_w = row.indent.width();
        if indent_w >= remaining {
            return Line::from(Span::raw(truncate_to_width(row.indent, remaining, ascii)));
        }
        spans.push(Span::raw(row.indent.to_owned()));
        remaining -= indent_w;
    }

    let icon_prefix = format!("{} ", row.icon);
    let icon_w = icon_prefix.width();
    if icon_w >= remaining {
        spans.push(Span::styled(
            truncate_to_width(&icon_prefix, remaining, ascii),
            row.icon_style,
        ));
        return Line::from(spans);
    }
    spans.push(Span::styled(icon_prefix, row.icon_style));
    remaining -= icon_w;

    let name = crate::sanitize_body_line(row.name);
    let name_w = name.width();
    if name_w >= remaining {
        spans.push(Span::styled(
            truncate_to_width(&name, remaining, ascii),
            row.name_style,
        ));
        return Line::from(spans);
    }
    spans.push(Span::styled(name.into_owned(), row.name_style));
    remaining -= name_w;

    if let Some(version) = row.version {
        let version_text = format!(" {}", crate::sanitize_body_line(version));
        let version_w = version_text.width();
        if version_w <= remaining {
            spans.push(Span::styled(version_text, row.detail_style));
            remaining -= version_w;
        }
    }

    let detail = crate::sanitize_body_line(row.detail);
    if !detail.is_empty() && remaining > 2 {
        remaining -= 2;
        spans.push(Span::styled(
            format!("  {}", truncate_to_width(&detail, remaining, ascii)),
            row.detail_style,
        ));
    }

    Line::from(spans)
}
