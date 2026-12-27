//! Inline SVG Activity Rhythm charts (hour-of-day and day-of-week distributions).

use maud::{Html, html};

use super::charts::{DisclosureHeader, PlotBounds, render_axis_baseline, render_data_disclosure};
use crate::db::{ActivityRhythm, HourlyActivity, WeekdayActivity};
use crate::format::{format_hour_range, format_int, format_tokens, format_turns, format_weekday};
use crate::metrics::{u64_to_f64, usize_to_f64};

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

struct RhythmBucket {
    label: String,
    tick_label: Option<String>,
    turns: u64,
    tokens: u64,
    is_peak: bool,
}

struct RhythmCardConfig<'a> {
    svg_id: &'static str,
    title: &'static str,
    empty_text: &'static str,
    peak_prefix: &'static str,
    fallback_takeaway: &'static str,
    desc_prefix: &'static str,
    disclosure_caption: &'static str,
    bucket_header: &'static str,
    buckets: &'a [RhythmBucket],
}

struct RhythmBar {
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
    let buckets: Vec<RhythmBucket> = by_hour
        .iter()
        .map(|entry| {
            let show_tick = matches!(entry.hour, 0 | 6 | 12 | 18 | 23);
            RhythmBucket {
                label: format_hour_range(entry.hour),
                tick_label: show_tick.then(|| format!("{:02}", entry.hour)),
                turns: entry.turns,
                tokens: entry.tokens,
                is_peak: peak_hour == Some(entry.hour),
            }
        })
        .collect();

    render_rhythm_card(&RhythmCardConfig {
        svg_id: "rhythm-hour-chart",
        title: "Activity by hour of day (local time, 00-23)",
        empty_text: "No hourly activity recorded in this timeframe.",
        peak_prefix: "Peak hour",
        fallback_takeaway: "Hourly token distribution across local hours 00-23 (axis starts at 0).",
        desc_prefix: "Bar chart of local hourly activity from 00 to 23.",
        disclosure_caption: "Activity by local hour of day",
        bucket_header: "Hour (local)",
        buckets: &buckets,
    })
}

fn render_weekday_card(by_weekday: &[WeekdayActivity], peak_weekday: Option<u8>) -> Html {
    let buckets: Vec<RhythmBucket> = by_weekday
        .iter()
        .map(|entry| {
            let label = format_weekday(entry.weekday).to_owned();
            RhythmBucket {
                tick_label: Some(label.clone()),
                label,
                turns: entry.turns,
                tokens: entry.tokens,
                is_peak: peak_weekday == Some(entry.weekday),
            }
        })
        .collect();

    render_rhythm_card(&RhythmCardConfig {
        svg_id: "rhythm-weekday-chart",
        title: "Activity by day of week (Mon-Sun)",
        empty_text: "No weekday activity recorded in this timeframe.",
        peak_prefix: "Peak day",
        fallback_takeaway: "Activity distribution from Monday through Sunday (axis starts at 0).",
        desc_prefix: "Bar chart of activity by day of week from Mon to Sun.",
        disclosure_caption: "Activity by day of week",
        bucket_header: "Day",
        buckets: &buckets,
    })
}

fn render_rhythm_card(config: &RhythmCardConfig<'_>) -> Html {
    let has_activity = config.buckets.iter().any(|b| b.tokens > 0 || b.turns > 0);
    if !has_activity {
        return html! {
            div class="chart-card" {
                h3 class="chart-title" { (config.title) }
                div class="chart-empty" { (config.empty_text) }
            }
        };
    }

    let use_tokens = config.buckets.iter().any(|b| b.tokens > 0);
    let peak = config.buckets.iter().find(|b| b.is_peak);
    let takeaway = match peak {
        Some(entry) => format!(
            "{} {} reached {} tokens across {} (axis starts at 0).",
            config.peak_prefix,
            entry.label,
            format_tokens(entry.tokens),
            format_turns(entry.turns)
        ),
        None => config.fallback_takeaway.to_owned(),
    };
    let desc = match peak {
        Some(entry) => format!(
            "{} {} was {} with {} tokens.",
            config.desc_prefix,
            config.peak_prefix,
            entry.label,
            format_tokens(entry.tokens)
        ),
        None => config.desc_prefix.to_owned(),
    };

    let bars: Vec<RhythmBar> = config
        .buckets
        .iter()
        .map(|entry| RhythmBar {
            tick_label: entry.tick_label.clone(),
            value: if use_tokens {
                entry.tokens
            } else {
                entry.turns
            },
            tooltip: format!(
                "{}: {} tokens ({})",
                entry.label,
                format_int(entry.tokens),
                format_turns(entry.turns)
            ),
            is_peak: entry.is_peak,
        })
        .collect();

    let headers = [
        DisclosureHeader {
            label: config.bucket_header,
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
    let rows: Vec<Vec<String>> = config
        .buckets
        .iter()
        .map(|entry| {
            vec![
                entry.label.clone(),
                format_int(entry.turns),
                format_int(entry.tokens),
            ]
        })
        .collect();

    html! {
        div class="chart-card" {
            h3 class="chart-title" { (config.title) }
            p class="chart-takeaway" { (takeaway) }
            (render_rhythm_svg(&RhythmChartSpec {
                svg_id: config.svg_id,
                svg_title: config.title,
                svg_desc: desc,
                value_uses_tokens: use_tokens,
                bars: &bars,
            }))
            (render_data_disclosure(config.disclosure_caption, &headers, &rows))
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
                        fill=(fill) {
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
