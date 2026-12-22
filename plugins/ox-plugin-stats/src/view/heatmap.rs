//! 24-week daily activity heatmap renderer for the `/stats` Overview tab.

use ox_tui_ansi::render_widget_to_ansi;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::section_heading_line;
use super::table::{TableSpec, render_table_widget, table_height};
use super::theme::{DrawCtx, StatsTheme, fg_only};
use crate::db::{DailyActivity, parse_ymd};
use crate::metrics::active_days_count;

const PAIR_GAP_WIDTH: u16 = 3;
const HEATMAP_GUTTER_WIDTH: usize = 4;

pub(super) fn render_heatmap(days: &[DailyActivity], width: u16, ctx: DrawCtx) -> Vec<String> {
    let lines = heatmap_lines(days, width, ctx);
    let height = u16::try_from(lines.len()).unwrap_or(0);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        frame.render_widget(Paragraph::new(lines), frame.area());
    })
}

pub(super) fn render_heatmap_and_table(
    days: &[DailyActivity],
    table: &TableSpec,
    width: u16,
    ctx: DrawCtx,
) -> Vec<String> {
    let left_w = u16::try_from(u32::from(width.saturating_sub(PAIR_GAP_WIDTH)) * 52 / 100)
        .unwrap_or(width)
        .max(28);
    let left_lines = heatmap_lines(days, left_w, ctx);
    let left_h = u16::try_from(left_lines.len()).unwrap_or(0);
    let height = left_h.max(table_height(table));
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        let cols = Layout::horizontal([
            Constraint::Length(left_w),
            Constraint::Length(PAIR_GAP_WIDTH),
            Constraint::Min(0),
        ])
        .split(frame.area());
        frame.render_widget(Paragraph::new(left_lines), cols[0]);
        let rule_lines: Vec<Line<'static>> = (0..height)
            .map(|_| Line::styled(format!(" {} ", ctx.glyphs.rule_v), ctx.theme.border))
            .collect();
        frame.render_widget(Paragraph::new(rule_lines), cols[1]);
        render_table_widget(frame, cols[2], table, ctx);
    })
}

struct HeatmapWeek<'a> {
    month: Option<u32>,
    slots: [Option<&'a DailyActivity>; 7],
}

fn heatmap_lines(days: &[DailyActivity], width: u16, ctx: DrawCtx) -> Vec<Line<'static>> {
    let active_days = active_days_count(days);
    let subtitle = if active_days == 1 {
        "1 active day".to_owned()
    } else {
        format!("{active_days} active days")
    };
    let width_usize = usize::from(width);
    let mut lines = vec![section_heading_line(
        "Activity (last 24 weeks)",
        Some(&subtitle),
        ctx,
    )];
    if days.is_empty() {
        lines.push(Line::styled("No activity data.", ctx.theme.muted));
        return lines;
    }

    let weeks = build_heatmap_weeks(days);
    let max_weeks = width_usize.saturating_sub(HEATMAP_GUTTER_WIDTH) / 2;
    let visible = if max_weeks == 0 {
        &weeks[weeks.len().saturating_sub(1)..]
    } else if weeks.len() > max_weeks {
        &weeks[weeks.len() - max_weeks..]
    } else {
        &weeks[..]
    };

    if let Some(month_line) = build_month_header(visible, width_usize, ctx) {
        lines.push(month_line);
    }

    let day_labels = ["Mon ", "    ", "Wed ", "    ", "Fri ", "    ", "    "];
    for (dow, label) in day_labels.iter().enumerate() {
        let mut spans = vec![Span::styled(*label, ctx.theme.muted)];
        for (week_idx, week) in visible.iter().enumerate() {
            if week_idx > 0 {
                spans.push(Span::raw(" "));
            }
            if let Some(day) = week.slots[dow] {
                let level = usize::from(day.level.min(4));
                spans.push(Span::styled(
                    ctx.glyphs.heatmap_levels[level],
                    heatmap_level_style(level, ctx.theme),
                ));
            } else {
                spans.push(Span::raw(" "));
            }
        }
        lines.push(Line::from(spans));
    }

    let mut legend = vec![Span::styled("Less ", ctx.theme.muted)];
    for (level, glyph) in ctx.glyphs.heatmap_levels.iter().enumerate() {
        if level > 0 {
            legend.push(Span::raw(" "));
        }
        legend.push(Span::styled(*glyph, heatmap_level_style(level, ctx.theme)));
    }
    legend.push(Span::styled(" More", ctx.theme.muted));
    let used: usize = legend.iter().map(Span::width).sum();
    if used + " (tokens)".width() <= width_usize {
        legend.push(Span::styled(" (tokens)", ctx.theme.muted));
    }
    lines.push(Line::from(legend));
    lines
}

fn build_heatmap_weeks(days: &[DailyActivity]) -> Vec<HeatmapWeek<'_>> {
    let mut weeks: Vec<HeatmapWeek<'_>> = Vec::new();
    let mut current_week: Option<i64> = None;

    for (idx, day) in days.iter().enumerate() {
        let (week_key, dow, month) = if let Some((ordinal, month)) = parse_ymd(&day.date) {
            let dow = usize::try_from((ordinal + 3).rem_euclid(7)).unwrap_or(0);
            let week_key = (ordinal - i64::try_from(dow).unwrap_or(0)).div_euclid(7);
            (week_key, dow, Some(month))
        } else {
            (i64::try_from(idx / 7).unwrap_or(0), idx % 7, None)
        };

        if current_week != Some(week_key) {
            weeks.push(HeatmapWeek {
                month,
                slots: [None; 7],
            });
            current_week = Some(week_key);
        }
        if let Some(week) = weeks.last_mut() {
            if week.month.is_none() {
                week.month = month;
            }
            week.slots[dow] = Some(day);
        }
    }
    weeks
}

fn build_month_header(
    weeks: &[HeatmapWeek<'_>],
    width: usize,
    ctx: DrawCtx,
) -> Option<Line<'static>> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut header = " ".repeat(HEATMAP_GUTTER_WIDTH);
    let mut prev_month = None;
    for (week_idx, week) in weeks.iter().enumerate() {
        let target_col = HEATMAP_GUTTER_WIDTH + week_idx * 2;
        if let Some(month) = week.month
            && prev_month != Some(month)
            && let Some(label) = MONTHS.get(usize::try_from(month.saturating_sub(1)).unwrap_or(12))
            && header.len() <= target_col
            && target_col + label.len() <= width
        {
            header.push_str(&" ".repeat(target_col - header.len()));
            header.push_str(label);
            prev_month = Some(month);
        }
    }
    (!header.trim().is_empty()).then(|| Line::styled(header, ctx.theme.muted))
}

fn heatmap_level_style(level: usize, theme: StatsTheme) -> Style {
    match level {
        0 => theme.muted,
        1 => fg_only(theme.border_focused),
        2 => fg_only(theme.link),
        3 => fg_only(theme.ok),
        _ => fg_only(theme.ok).add_modifier(Modifier::BOLD),
    }
}
