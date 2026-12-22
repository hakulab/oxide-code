//! Live session context window meter and breakdown table for the `/stats` Context tab.

use ox_protocol::plugin::SessionContextSnapshot;
use ox_tui_ansi::render_widget_to_ansi;
use ratatui::layout::Alignment;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::table::{TableSpec, render_table_lines};
use super::theme::{DrawCtx, fg_only};
use super::{render_notice, rounded_share_cells, section_heading_line};
use crate::db::u64_to_f64;
use crate::format::{format_opt, format_pct, format_tokens};
use crate::metrics::ratio_pct;

struct ContextTotals {
    used: u64,
    total: u64,
    free: u64,
    system: u64,
    conversation: u64,
    window: Option<u64>,
    fill_pct: Option<f64>,
}

pub(super) fn build_context_lines(
    snapshot: &SessionContextSnapshot,
    width: u16,
    ctx: DrawCtx,
) -> Vec<String> {
    let conversation = snapshot
        .user_tokens
        .saturating_add(snapshot.assistant_tokens)
        .saturating_add(snapshot.compaction_summary_tokens)
        .saturating_add(snapshot.attachment_tokens);
    let effective_system = if snapshot.system_tokens > 0 {
        snapshot.system_tokens
    } else {
        snapshot
            .instructions_tokens
            .saturating_add(snapshot.skills_tokens)
            .saturating_add(snapshot.mcp_index_tokens)
    };
    let estimated_used = effective_system
        .saturating_add(snapshot.tool_schema_tokens)
        .saturating_add(conversation)
        .saturating_add(snapshot.tool_output_tokens)
        .saturating_add(snapshot.reasoning_tokens);
    let used = if snapshot.latest_context_tokens > 0 {
        snapshot.latest_context_tokens
    } else {
        estimated_used
    };
    let window = snapshot.context_window.filter(|&w| w > 0);
    let total = window.unwrap_or(used);
    let free = total.saturating_sub(used);
    let fill_pct = window.map(|w| ratio_pct(used, w));
    let (status_label, status_style, notice_icon, notice_style, notice_text) = match fill_pct {
        Some(pct) if pct > 80.0 => (
            "Near limit",
            ctx.theme.error,
            ctx.glyphs.notice_warning,
            ctx.theme.warn,
            "Context is near capacity. Run /compact [focus] to summarize history or /clear to reset.",
        ),
        Some(pct) if pct >= 60.0 => (
            "Caution",
            ctx.theme.warn,
            ctx.glyphs.notice_tip,
            ctx.theme.ok,
            "Context usage is elevated. Run /compact [focus] to reclaim space or /clear to reset.",
        ),
        _ => (
            "Healthy",
            ctx.theme.ok,
            ctx.glyphs.notice_tip,
            ctx.theme.ok,
            "Context usage is healthy. Run /compact [focus] to trim older history or /clear to reset.",
        ),
    };
    let totals = ContextTotals {
        used,
        total,
        free,
        system: effective_system,
        conversation,
        window,
        fill_pct,
    };

    let used_segments = [
        (effective_system, fg_only(ctx.theme.title)),
        (snapshot.tool_schema_tokens, fg_only(ctx.theme.accent)),
        (conversation, fg_only(ctx.theme.ok)),
        (snapshot.tool_output_tokens, fg_only(ctx.theme.warn)),
        (snapshot.reasoning_tokens, fg_only(ctx.theme.error)),
    ];

    let mut lines = render_context_meter(
        snapshot,
        &totals,
        (status_label, status_style),
        &used_segments,
        width,
        ctx,
    );
    let table = build_context_table_spec(snapshot, &totals, &used_segments, ctx);

    lines.push(String::new());
    lines.extend(render_table_lines(&table, width, ctx));
    lines.push(String::new());
    lines.extend(render_notice(
        notice_icon,
        notice_style,
        notice_text,
        width,
        ctx,
    ));
    lines
}

fn render_context_meter(
    snapshot: &SessionContextSnapshot,
    totals: &ContextTotals,
    (status_label, status_style): (&str, Style),
    segments: &[(u64, Style)],
    width: u16,
    ctx: DrawCtx,
) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let sep = ctx.glyphs.sep;
    let model_label = match &snapshot.provider {
        Some(provider) => format!("{} ({provider})", snapshot.model),
        None => snapshot.model.clone(),
    };
    let summary = match totals.fill_pct {
        Some(pct) => format!(
            "{} ({} / {})",
            format_pct(pct.clamp(0.0, 999.9)),
            format_tokens(totals.used),
            format_tokens(totals.total)
        ),
        None => format!("{} used (window unknown)", format_tokens(totals.used)),
    };

    let mut meter_lines: Vec<Line<'static>> = Vec::new();
    let badge = format!("[{status_label}]");
    let left_w = "Context Window".width() + sep.width() + model_label.width();
    let right_w = badge.width() + 1 + summary.width();
    if left_w + 2 + right_w <= usize::from(width) {
        meter_lines.push(Line::from(vec![
            Span::styled("Context Window", ctx.theme.heading),
            Span::styled(format!("{sep}{model_label}"), ctx.theme.muted),
            Span::raw(" ".repeat(usize::from(width).saturating_sub(left_w + right_w))),
            Span::styled(badge, status_style),
            Span::raw(" "),
            Span::styled(summary, ctx.theme.fg),
        ]));
    } else {
        meter_lines.push(section_heading_line(
            "Context Window",
            Some(&model_label),
            ctx,
        ));
        meter_lines.push(Line::from(vec![
            Span::styled(badge, status_style),
            Span::raw(" "),
            Span::styled(summary, ctx.theme.fg),
        ]));
    }
    if let Some(window) = totals.window
        && let Some(threshold) = snapshot
            .compaction_threshold_tokens
            .map(|tokens| ratio_pct(tokens, window))
            .or_else(|| snapshot.auto_compact_threshold_pct.map(f64::from))
    {
        meter_lines.push(meter_threshold_line(
            threshold,
            snapshot.compaction_threshold_tokens,
            width,
            ctx,
        ));
    }
    meter_lines.push(meter_bar_line(totals.total, segments, width, ctx));
    if snapshot.session_cache_read_tokens > 0 || snapshot.session_cache_write_tokens > 0 {
        let total_prompt = snapshot
            .session_input_tokens
            .saturating_add(snapshot.session_cache_read_tokens)
            .saturating_add(snapshot.session_cache_write_tokens);
        let hit_pct = format_pct(ratio_pct(snapshot.session_cache_read_tokens, total_prompt));
        let detail = format!(
            "{hit_pct} hit ({} read{sep}{} write)",
            format_tokens(snapshot.session_cache_read_tokens),
            format_tokens(snapshot.session_cache_write_tokens),
        );
        meter_lines.push(Line::from(vec![
            Span::styled("Prompt cache", ctx.theme.muted),
            Span::styled(sep, ctx.theme.muted),
            Span::styled(detail, ctx.theme.fg),
        ]));
    }

    let h = u16::try_from(meter_lines.len()).unwrap_or(1);
    render_widget_to_ansi(width, h, |frame| {
        frame.render_widget(Paragraph::new(meter_lines), frame.area());
    })
}

fn build_context_table_spec(
    snapshot: &SessionContextSnapshot,
    totals: &ContextTotals,
    used_segments: &[(u64, Style)],
    ctx: DrawCtx,
) -> TableSpec {
    let sep = ctx.glyphs.sep;
    let share = |t: u64| format_pct(ratio_pct(t, totals.total));
    let tool_defs = if snapshot.deferred_tools_loaded > 0 {
        format!(
            "{} tools ({} deferred loaded)",
            snapshot.tool_count, snapshot.deferred_tools_loaded
        )
    } else {
        format!("{} tools", snapshot.tool_count)
    };
    let tool_out = match &snapshot.largest_tool_output {
        Some((name, tokens)) => format!(
            "{} results{sep}largest: {name} ({})",
            snapshot.tool_result_count,
            format_tokens(*tokens)
        ),
        None => format!("{} results", snapshot.tool_result_count),
    };
    let mut rows = vec![
        vec![
            "System prompt".into(),
            format_tokens(totals.system),
            share(totals.system),
            format_system_prompt_details(snapshot, sep),
        ],
        vec![
            "Tool definitions".into(),
            format_tokens(snapshot.tool_schema_tokens),
            share(snapshot.tool_schema_tokens),
            tool_defs,
        ],
        vec![
            "Conversation messages".into(),
            format_tokens(totals.conversation),
            share(totals.conversation),
            format_conversation_details(snapshot, sep),
        ],
        vec![
            "Tool outputs".into(),
            format_tokens(snapshot.tool_output_tokens),
            share(snapshot.tool_output_tokens),
            tool_out,
        ],
        vec![
            "Reasoning / thinking".into(),
            format_tokens(snapshot.reasoning_tokens),
            share(snapshot.reasoning_tokens),
            "Reasoning blocks".into(),
        ],
    ];
    let mut row_swatches: Vec<Option<(&'static str, Style)>> = used_segments
        .iter()
        .enumerate()
        .map(|(i, &(_, style))| {
            Some((
                ctx.glyphs.meter_segments[i % ctx.glyphs.meter_segments.len()],
                style,
            ))
        })
        .collect();
    if totals.window.is_some() {
        rows.push(vec![
            "Free space".into(),
            format_tokens(totals.free),
            share(totals.free),
            "Remaining context window".into(),
        ]);
        row_swatches.push(Some((ctx.glyphs.meter_empty, fg_only(ctx.theme.muted))));
    }
    TableSpec {
        title: Some("Context Breakdown"),
        show_header: true,
        columns: &[
            ("Category", Alignment::Left, 0),
            ("Tokens", Alignment::Right, 0),
            ("Share", Alignment::Right, 1),
            ("Details", Alignment::Left, 2),
        ],
        rows,
        row_swatches,
        footer: Some(vec![
            "Total Used".to_owned(),
            format_tokens(totals.used),
            format_opt(totals.fill_pct, format_pct),
            totals.window.map_or_else(
                || "Window size unknown".to_owned(),
                |w| match snapshot.compaction_threshold_tokens {
                    Some(threshold) => format!(
                        "of {} window{sep}compact at {}",
                        format_tokens(w),
                        format_tokens(threshold)
                    ),
                    None => format!("of {} window", format_tokens(w)),
                },
            ),
        ]),
    }
}

fn format_system_prompt_details(snapshot: &SessionContextSnapshot, sep: &str) -> String {
    if snapshot.skills_tokens == 0 && snapshot.mcp_index_tokens == 0 {
        return "Active system prompt".to_owned();
    }
    let mut parts = Vec::new();
    if snapshot.instructions_tokens > 0 {
        parts.push(format!(
            "instructions {}",
            format_tokens(snapshot.instructions_tokens)
        ));
    }
    if snapshot.skills_tokens > 0 {
        parts.push(format!("skills {}", format_tokens(snapshot.skills_tokens)));
    }
    if snapshot.mcp_index_tokens > 0 {
        parts.push(format!(
            "MCP index {}",
            format_tokens(snapshot.mcp_index_tokens)
        ));
    }
    parts.join(sep)
}

fn format_conversation_details(snapshot: &SessionContextSnapshot, sep: &str) -> String {
    if snapshot.compaction_summary_tokens > 0 {
        format!(
            "{} user{sep}{} assistant{sep}summary {}",
            snapshot.user_turns,
            snapshot.assistant_messages,
            format_tokens(snapshot.compaction_summary_tokens)
        )
    } else {
        format!(
            "{} user{sep}{} assistant",
            snapshot.user_turns, snapshot.assistant_messages
        )
    }
}

pub(super) fn meter_threshold_line(
    threshold: f64,
    threshold_tokens: Option<u64>,
    width: u16,
    ctx: DrawCtx,
) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let width_usize = usize::from(width);
    let clamped = threshold.clamp(0.0, 100.0);
    let marker_col = rounded_share_cells(clamped / 100.0, width.saturating_sub(1));
    let label = match threshold_tokens {
        Some(tokens) => format!("auto-compact {clamped:.0}% ({})", format_tokens(tokens)),
        None => format!("auto-compact {clamped:.0}%"),
    };
    let marker = ctx.glyphs.threshold_marker;

    if marker_col + marker.width() + 1 + label.width() <= width_usize {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col)),
            Span::styled(marker, ctx.theme.warn),
            Span::raw(" "),
            Span::styled(label, ctx.theme.muted),
        ])
    } else if marker_col > label.width() {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col - label.width() - 1)),
            Span::styled(label, ctx.theme.muted),
            Span::raw(" "),
            Span::styled(marker, ctx.theme.warn),
        ])
    } else {
        Line::from(vec![
            Span::raw(" ".repeat(marker_col)),
            Span::styled(marker, ctx.theme.warn),
        ])
    }
}

fn meter_bar_line(
    total: u64,
    segments: &[(u64, Style)],
    width: u16,
    ctx: DrawCtx,
) -> Line<'static> {
    let width_usize = usize::from(width);
    let mut spans = Vec::new();
    let mut filled = 0usize;
    if total > 0 {
        for (idx, &(value, style)) in segments.iter().enumerate() {
            let share = (u64_to_f64(value) / u64_to_f64(total)).clamp(0.0, 1.0);
            let mut cells = rounded_share_cells(share, width);
            if value > 0 && cells == 0 && filled < width_usize {
                cells = 1;
            }
            cells = cells.min(width_usize.saturating_sub(filled));
            if cells > 0 {
                let glyph = ctx.glyphs.meter_segments[idx % ctx.glyphs.meter_segments.len()];
                spans.push(Span::styled(glyph.repeat(cells), style));
                filled += cells;
            }
        }
    }
    if filled < width_usize {
        spans.push(Span::styled(
            ctx.glyphs.meter_empty.repeat(width_usize - filled),
            ctx.theme.muted,
        ));
    }
    Line::from(spans)
}
