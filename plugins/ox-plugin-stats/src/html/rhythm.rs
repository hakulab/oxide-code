//! Inline SVG Activity Rhythm charts (hour-of-day and day-of-week distributions).

use maud::{Html, html};

use super::charts::{
    DisclosureHeader, PlotBounds, render_axis_baseline, render_data_disclosure, usize_to_f64,
};
use crate::db::{ActivityRhythm, HourlyActivity, WeekdayActivity, u64_to_f64};
use crate::format::{format_hour_range, format_int, format_tokens, format_turns, format_weekday};

const WIDTH: f64 = 380.0;
const HEIGHT: f64 = 176.0;
const PAD_L: f64 = 48.0;
const PAD_R: f64 = 12.0;
const PAD_T: f64 = 16.0;
const PAD_B: f64 = 26.0;
const PLOT_W: f64 = WIDTH - PAD_L - PAD_R;
const PLOT_H: f64 = HEIGHT - PAD_T - PAD_B;
const BOUNDS: PlotBounds = PlotBounds {
    left: PAD_L,
    right: WIDTH - PAD_R,
    top: PAD_T,
    height: PLOT_H,
};

struct RhythmBar {
    label: String,
    tick_label: Option<String>,
    value: u64,
    tooltip: String,
    is_peak: bool,
}

struct RhythmChartSpec<'a> {
    svg_id: &'static str,
    svg_title: &'static str,
    svg_desc: String,
    value_uses_tokens: bool,
    bars: &'a [RhythmBar],
}

pub(super) fn render_rhythm(rhythm: &ActivityRhythm) -> Html {
    html! {
        section class="report-section" aria-labelledby="rhythm-heading" {
            h2 id="rhythm-heading" class="section-heading" { "Activity rhythm" }
            div class="rhythm-grid" {
                (render_hourly_card(&rhythm.by_hour, rhythm.peak_hour))
                (render_weekday_card(&rhythm.by_weekday, rhythm.peak_weekday))
            }
        }
    }
}

fn render_hourly_card(by_hour: &[HourlyActivity], peak_hour: Option<u8>) -> Html {
    let title = "Activity by hour of day (local time, 00-23)";
    let has_activity = by_hour.iter().any(|h| h.tokens > 0 || h.turns > 0);
    if !has_activity {
        return html! {
            div class="chart-card" {
                h3 class="chart-title" { (title) }
                div class="chart-empty" {
                    "No hourly activity recorded in this timeframe."
                }
            }
        };
    }

    let use_tokens = by_hour.iter().any(|h| h.tokens > 0);
    let peak_entry = peak_hour.and_then(|hour| by_hour.iter().find(|h| h.hour == hour));
    let takeaway = match peak_entry {
        Some(entry) => format!(
            "Peak hour {} reached {} tokens across {} (axis starts at 0).",
            format_hour_range(entry.hour),
            format_tokens(entry.tokens),
            format_turns(entry.turns)
        ),
        None => "Hourly token distribution across local hours 00-23 (axis starts at 0).".to_owned(),
    };

    let bars: Vec<RhythmBar> = by_hour
        .iter()
        .map(|entry| {
            let show_tick = matches!(entry.hour, 0 | 6 | 12 | 18 | 23);
            RhythmBar {
                label: format_hour_range(entry.hour),
                tick_label: show_tick.then(|| format!("{:02}", entry.hour)),
                value: if use_tokens {
                    entry.tokens
                } else {
                    entry.turns
                },
                tooltip: format!(
                    "{}: {} tokens ({})",
                    format_hour_range(entry.hour),
                    format_int(entry.tokens),
                    format_turns(entry.turns)
                ),
                is_peak: peak_hour == Some(entry.hour),
            }
        })
        .collect();

    let headers = [
        DisclosureHeader {
            label: "Hour (local)",
            num: false,
        },
        DisclosureHeader {
            label: "Turns",
            num: true,
        },
        DisclosureHeader {
            label: "Tokens",
            num: true,
        },
    ];
    let rows: Vec<Vec<String>> = by_hour
        .iter()
        .map(|entry| {
            vec![
                format_hour_range(entry.hour),
                format_int(entry.turns),
                format_int(entry.tokens),
            ]
        })
        .collect();

    let desc = match peak_entry {
        Some(entry) => format!(
            "Bar chart of local hourly activity from 00 to 23. Peak hour was {} with {} tokens.",
            format_hour_range(entry.hour),
            format_tokens(entry.tokens)
        ),
        None => "Bar chart of local hourly activity from 00 to 23.".to_owned(),
    };

    html! {
        div class="chart-card" {
            h3 class="chart-title" { (title) }
            p class="chart-takeaway" { (takeaway) }
            (render_rhythm_svg(&RhythmChartSpec {
                svg_id: "rhythm-hour-chart",
                svg_title: title,
                svg_desc: desc,
                value_uses_tokens: use_tokens,
                bars: &bars,
            }))
            (render_data_disclosure("Activity by local hour of day", &headers, &rows))
        }
    }
}

fn render_weekday_card(by_weekday: &[WeekdayActivity], peak_weekday: Option<u8>) -> Html {
    let title = "Activity by day of week (Mon-Sun)";
    let has_activity = by_weekday.iter().any(|d| d.tokens > 0 || d.turns > 0);
    if !has_activity {
        return html! {
            div class="chart-card" {
                h3 class="chart-title" { (title) }
                div class="chart-empty" {
                    "No weekday activity recorded in this timeframe."
                }
            }
        };
    }

    let use_tokens = by_weekday.iter().any(|d| d.tokens > 0);
    let peak_entry = peak_weekday.and_then(|day| by_weekday.iter().find(|d| d.weekday == day));
    let takeaway = match peak_entry {
        Some(entry) => format!(
            "Peak day {} reached {} tokens across {} (axis starts at 0).",
            format_weekday(entry.weekday),
            format_tokens(entry.tokens),
            format_turns(entry.turns)
        ),
        None => "Activity distribution from Monday through Sunday (axis starts at 0).".to_owned(),
    };

    let bars: Vec<RhythmBar> = by_weekday
        .iter()
        .map(|entry| {
            let label = format_weekday(entry.weekday).to_owned();
            RhythmBar {
                tick_label: Some(label.clone()),
                label,
                value: if use_tokens {
                    entry.tokens
                } else {
                    entry.turns
                },
                tooltip: format!(
                    "{}: {} tokens ({})",
                    format_weekday(entry.weekday),
                    format_int(entry.tokens),
                    format_turns(entry.turns)
                ),
                is_peak: peak_weekday == Some(entry.weekday),
            }
        })
        .collect();

    let headers = [
        DisclosureHeader {
            label: "Day",
            num: false,
        },
        DisclosureHeader {
            label: "Turns",
            num: true,
        },
        DisclosureHeader {
            label: "Tokens",
            num: true,
        },
    ];
    let rows: Vec<Vec<String>> = by_weekday
        .iter()
        .map(|entry| {
            vec![
                format_weekday(entry.weekday).to_owned(),
                format_int(entry.turns),
                format_int(entry.tokens),
            ]
        })
        .collect();

    let desc = match peak_entry {
        Some(entry) => format!(
            "Bar chart of activity by day of week from Mon to Sun. Peak day was {} with {} tokens.",
            format_weekday(entry.weekday),
            format_tokens(entry.tokens)
        ),
        None => "Bar chart of activity by day of week from Mon to Sun.".to_owned(),
    };

    html! {
        div class="chart-card" {
            h3 class="chart-title" { (title) }
            p class="chart-takeaway" { (takeaway) }
            (render_rhythm_svg(&RhythmChartSpec {
                svg_id: "rhythm-weekday-chart",
                svg_title: title,
                svg_desc: desc,
                value_uses_tokens: use_tokens,
                bars: &bars,
            }))
            (render_data_disclosure("Activity by day of week", &headers, &rows))
        }
    }
}

fn render_rhythm_svg(spec: &RhythmChartSpec<'_>) -> Html {
    let len = spec.bars.len().max(1);
    let max_val = spec.bars.iter().map(|b| b.value).max().unwrap_or(0).max(1);
    let max_val_f = u64_to_f64(max_val);
    let max_label = if spec.value_uses_tokens {
        format_tokens(max_val)
    } else {
        format_int(max_val)
    };

    let slot_w = PLOT_W / usize_to_f64(len);
    let bar_w = (slot_w * 0.68).clamp(4.0, 28.0).min(slot_w);
    let bar_w_str = format!("{bar_w:.1}");
    let tick_y = format!("{:.0}", HEIGHT - 8.0);
    let title_id = format!("{}-title", spec.svg_id);
    let desc_id = format!("{}-desc", spec.svg_id);
    let labelled_by = format!("{title_id} {desc_id}");

    html! {
        svg class="chart-svg"
            viewBox="0 0 380 176"
            role="img"
            aria-labelledby=(labelled_by) {
            title id=(title_id) { (spec.svg_title) }
            desc id=(desc_id) { (spec.svg_desc) }
            (render_axis_baseline(BOUNDS, &max_label, "0"))
            @for (idx, bar) in spec.bars.iter().enumerate() {
                @let x = PAD_L + usize_to_f64(idx) * slot_w + (slot_w - bar_w) / 2.0;
                @let x_str = format!("{x:.1}");
                @if bar.value > 0 {
                    @let h = ((u64_to_f64(bar.value) / max_val_f) * PLOT_H).max(1.5);
                    @let y = PAD_T + PLOT_H - h;
                    @let fill = if bar.is_peak { "var(--accent)" } else { "var(--heat-2)" };
                    rect x=(x_str)
                        y=(format!("{y:.1}"))
                        width=(bar_w_str)
                        height=(format!("{h:.1}"))
                        rx="2"
                        fill=(fill)
                        data-label=(bar.label) {
                        title { (bar.tooltip) }
                    }
                }
                @if let Some(tick) = &bar.tick_label {
                    text x=(format!("{:.1}", x + bar_w / 2.0))
                        y=(tick_y)
                        text-anchor="middle"
                        font-size="10"
                        fill="var(--ink-secondary)" {
                        (tick)
                    }
                }
            }
        }
    }
}
