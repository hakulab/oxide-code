//! Inline SVG trend charts and accessible data-table disclosures.

use std::fmt::Write as _;

use maud::{Html, html};

use crate::db::{DailyTrendPoint, u64_to_f64};
use crate::format::{format_int, format_pct, format_tokens};
use crate::metrics::i64_to_f64;

const TOKEN_SERIES: [TokenSeries; 4] = [
    TokenSeries {
        label: "Input",
        color: "var(--series-input)",
        swatch_style: "background:var(--series-input)",
        extract: |d| d.input_tokens,
    },
    TokenSeries {
        label: "Output",
        color: "var(--series-output)",
        swatch_style: "background:var(--series-output)",
        extract: |d| d.output_tokens,
    },
    TokenSeries {
        label: "Cache read",
        color: "var(--series-cache-read)",
        swatch_style: "background:var(--series-cache-read)",
        extract: |d| d.cache_read_tokens,
    },
    TokenSeries {
        label: "Cache write",
        color: "var(--series-cache-write)",
        swatch_style: "background:var(--series-cache-write)",
        extract: |d| d.cache_write_tokens,
    },
];

struct TokenSeries {
    label: &'static str,
    color: &'static str,
    swatch_style: &'static str,
    extract: fn(&DailyTrendPoint) -> u64,
}

#[derive(Clone, Copy)]
pub(super) struct PlotBounds {
    pub(super) left: f64,
    pub(super) right: f64,
    pub(super) top: f64,
    pub(super) height: f64,
}

struct LineChartConfig<'a> {
    id: &'static str,
    title: &'static str,
    desc: &'static str,
    caption_text: &'static str,
    empty_text: &'static str,
    color: &'static str,
    fixed_max: Option<f64>,
    value_label: &'static str,
    format_axis: fn(f64) -> String,
    format_value: fn(f64) -> String,
    points: &'a [LinePoint<'a>],
}

struct LinePoint<'a> {
    date: &'a str,
    value: f64,
}

pub(super) struct DisclosureHeader {
    pub(super) label: &'static str,
    pub(super) num: bool,
}

pub(super) fn render_trends(trends: &[DailyTrendPoint]) -> Html {
    let cost_points: Vec<LinePoint<'_>> = trends
        .iter()
        .filter_map(|point| {
            point.cost_micros.map(|micros| LinePoint {
                date: &point.date,
                value: i64_to_f64(micros) / 1_000_000.0,
            })
        })
        .collect();
    let cache_points: Vec<LinePoint<'_>> = trends
        .iter()
        .filter_map(|point| {
            point.cache_hit_pct.map(|pct| LinePoint {
                date: &point.date,
                value: pct,
            })
        })
        .collect();

    html! {
        section class="report-section" aria-labelledby="trends-heading" {
            h2 id="trends-heading" class="section-heading" { "Daily trends" }
            div class="charts-grid" {
                (render_tokens_chart(trends))
                (render_line_chart(&LineChartConfig {
                    id: "cost-chart",
                    title: "Daily estimated cost",
                    desc: "Line chart of estimated daily provider cost in USD.",
                    caption_text: "Daily estimated spend in USD",
                    empty_text: "No priced usage events recorded in this timeframe.",
                    color: "var(--series-cost)",
                    fixed_max: None,
                    value_label: "Est. cost (USD)",
                    format_axis: format_cost_axis_usd,
                    format_value: format_dollars_value,
                    points: &cost_points,
                }))
                (render_line_chart(&LineChartConfig {
                    id: "cache-chart",
                    title: "Daily cache hit rate",
                    desc: "Line chart of daily prompt cache hit percentage from 0% to 100%.",
                    caption_text: "Daily prompt cache hit ratio (%)",
                    empty_text: "No prompt cache samples recorded in this timeframe.",
                    color: "var(--series-cache-pct)",
                    fixed_max: Some(100.0),
                    value_label: "Cache hit (%)",
                    format_axis: format_pct_axis,
                    format_value: format_pct,
                    points: &cache_points,
                }))
            }
        }
    }
}

fn render_tokens_chart(trends: &[DailyTrendPoint]) -> Html {
    let Some(peak) = trends.iter().max_by_key(|d| d.total_tokens()) else {
        return html! {
            div class="chart-card" {
                h3 class="chart-title" { "Daily token volume" }
                div class="chart-empty" { "No daily token activity recorded in this timeframe." }
            }
        };
    };

    let headers = [
        DisclosureHeader {
            label: "Date",
            num: false,
        },
        DisclosureHeader {
            label: "Input",
            num: true,
        },
        DisclosureHeader {
            label: "Output",
            num: true,
        },
        DisclosureHeader {
            label: "Cache read",
            num: true,
        },
        DisclosureHeader {
            label: "Cache write",
            num: true,
        },
        DisclosureHeader {
            label: "Total",
            num: true,
        },
    ];
    let rows: Vec<Vec<String>> = trends
        .iter()
        .map(|d| {
            vec![
                d.date.clone(),
                format_int(d.input_tokens),
                format_int(d.output_tokens),
                format_int(d.cache_read_tokens),
                format_int(d.cache_write_tokens),
                format_int(d.total_tokens()),
            ]
        })
        .collect();

    html! {
        div class="chart-card" {
            h3 class="chart-title" { "Daily token volume" }
            p class="chart-takeaway" {
                "Peak day " (peak.date) " reached " (format_tokens(peak.total_tokens()))
                " tokens (axis starts at 0)."
            }
            div class="chart-legend" {
                @for series in TOKEN_SERIES {
                    span class="chart-legend-item" {
                        span class="legend-swatch" style=(series.swatch_style) aria-hidden="true" {}
                        span { (series.label) }
                    }
                }
            }
            (render_tokens_svg(trends, peak))
            (render_data_disclosure("Daily token counts by bucket (tokens)", &headers, &rows))
        }
    }
}

fn render_tokens_svg(trends: &[DailyTrendPoint], peak: &DailyTrendPoint) -> Html {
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

    let max_val = peak.total_tokens().max(1);
    let max_val_f = u64_to_f64(max_val);
    let len = trends.len();
    let slot_w = PLOT_W / usize_to_f64(len);
    let bar_w = (slot_w * 0.72).clamp(1.0, 26.0).min(slot_w);
    let desc = format!(
        "Proportional stacked bars from zero across {len} days. Peak was {} on {}.",
        format_tokens(peak.total_tokens()),
        peak.date
    );
    let max_label = format_tokens(max_val);
    let bar_w_str = format!("{bar_w:.1}");
    let tick_y = format!("{:.0}", HEIGHT - 8.0);

    html! {
        svg class="chart-svg"
            viewBox="0 0 380 176"
            role="img"
            aria-labelledby="tokens-chart-title tokens-chart-desc" {
            title id="tokens-chart-title" { "Daily token volume stacked bar chart" }
            desc id="tokens-chart-desc" { (desc) }
            (render_axis_baseline(BOUNDS, &max_label, "0"))
            @for (idx, day) in trends.iter().enumerate() {
                @let x = PAD_L + usize_to_f64(idx) * slot_w + (slot_w - bar_w) / 2.0;
                @let x_str = format!("{x:.1}");
                @let segments = build_token_bar_segments(day, max_val_f, PAD_T + PLOT_H, PLOT_H);
                @for (y_str, h_str, color, tip) in segments {
                    rect x=(x_str) y=(y_str) width=(bar_w_str) height=(h_str) fill=(color) {
                        title { (tip) }
                    }
                }
                @if is_x_tick(idx, len) {
                    text x=(format!("{:.1}", x + bar_w / 2.0))
                        y=(tick_y)
                        text-anchor="middle"
                        font-size="10"
                        fill="var(--ink-secondary)" {
                        (short_date(&day.date))
                    }
                }
            }
        }
    }
}

fn build_token_bar_segments(
    day: &DailyTrendPoint,
    max_val_f: f64,
    baseline_y: f64,
    plot_h: f64,
) -> Vec<(String, String, &'static str, String)> {
    let mut y_cursor = baseline_y;
    let mut out = Vec::with_capacity(TOKEN_SERIES.len());
    for series in TOKEN_SERIES {
        let val = (series.extract)(day);
        if val == 0 {
            continue;
        }
        let h = (u64_to_f64(val) / max_val_f) * plot_h;
        y_cursor -= h;
        out.push((
            format!("{y_cursor:.1}"),
            format!("{:.1}", h.max(0.5)),
            series.color,
            format!("{} {}: {}", day.date, series.label, format_int(val)),
        ));
    }
    out
}

fn render_line_chart(config: &LineChartConfig<'_>) -> Html {
    let Some(latest) = config.points.last() else {
        return html! {
            div class="chart-card" {
                h3 class="chart-title" { (config.title) }
                div class="chart-empty" { (config.empty_text) }
            }
        };
    };

    let headers = [
        DisclosureHeader {
            label: "Date",
            num: false,
        },
        DisclosureHeader {
            label: config.value_label,
            num: true,
        },
    ];
    let rows: Vec<Vec<String>> = config
        .points
        .iter()
        .map(|p| vec![p.date.to_owned(), (config.format_value)(p.value)])
        .collect();

    html! {
        div class="chart-card" {
            h3 class="chart-title" { (config.title) }
            p class="chart-takeaway" {
                "Latest (" (latest.date) "): " ((config.format_value)(latest.value))
                " across " (config.points.len()) " days."
            }
            (render_line_svg(config))
            (render_data_disclosure(config.caption_text, &headers, &rows))
        }
    }
}

fn render_line_svg(config: &LineChartConfig<'_>) -> Html {
    const WIDTH: f64 = 380.0;
    const HEIGHT: f64 = 184.0;
    const PAD_L: f64 = 56.0;
    const PAD_R: f64 = 16.0;
    const PAD_T: f64 = 24.0;
    const PAD_B: f64 = 26.0;
    const PLOT_W: f64 = WIDTH - PAD_L - PAD_R;
    const PLOT_H: f64 = HEIGHT - PAD_T - PAD_B;
    const BOUNDS: PlotBounds = PlotBounds {
        left: PAD_L,
        right: WIDTH - PAD_R,
        top: PAD_T,
        height: PLOT_H,
    };

    let max_val = config.fixed_max.unwrap_or_else(|| {
        config
            .points
            .iter()
            .map(|p| p.value)
            .fold(0.0001_f64, f64::max)
    });
    let len = config.points.len();
    let coords: Vec<(f64, f64, &LinePoint<'_>)> = config
        .points
        .iter()
        .enumerate()
        .map(|(idx, point)| {
            let x = if len == 1 {
                PAD_L + PLOT_W / 2.0
            } else {
                PAD_L + (PLOT_W * usize_to_f64(idx)) / usize_to_f64(len - 1)
            };
            let clamped = point.value.clamp(0.0, max_val);
            let y = PAD_T + PLOT_H - (clamped / max_val) * PLOT_H;
            (x, y, point)
        })
        .collect();

    let title_id = format!("{}-title", config.id);
    let desc_id = format!("{}-desc", config.id);
    let labelled_by = format!("{title_id} {desc_id}");
    let top_axis = (config.format_axis)(max_val);
    let zero_axis = (config.format_axis)(0.0);

    html! {
        svg class="chart-svg"
            viewBox="0 0 380 184"
            role="img"
            aria-labelledby=(labelled_by) {
            title id=(title_id) { (config.title) }
            desc id=(desc_id) { (config.desc) }
            (render_axis_baseline(BOUNDS, &top_axis, &zero_axis))
            (render_line_series(config, &coords, HEIGHT))
            @if let Some(&(last_x, last_y, last_point)) = coords.last() {
                (render_endpoint_pill(
                    BOUNDS,
                    last_x,
                    last_y,
                    &(config.format_value)(last_point.value),
                ))
            }
        }
    }
}

fn render_line_series(
    config: &LineChartConfig<'_>,
    coords: &[(f64, f64, &LinePoint<'_>)],
    height: f64,
) -> Html {
    let len = coords.len();
    let path_d = (len > 1).then(|| {
        let mut d = String::with_capacity(len * 14);
        for (idx, &(x, y, _)) in coords.iter().enumerate() {
            if idx > 0 {
                d.push(' ');
            }
            let cmd = if idx == 0 { 'M' } else { 'L' };
            _ = write!(d, "{cmd} {x:.1} {y:.1}");
        }
        d
    });
    let dot_r = if len > 24 { "2.5" } else { "3.5" };
    let tick_y = format!("{:.0}", height - 8.0);

    html! {
        @if let Some(d) = path_d {
            path d=(d) fill="none" stroke=(config.color) stroke-width="2.2" {}
        }
        @for (idx, &(x, y, point)) in coords.iter().enumerate() {
            @let cx = format!("{x:.1}");
            @let cy = format!("{y:.1}");
            @let tip = format!("{}: {}", point.date, (config.format_value)(point.value));
            circle cx=(cx) cy=(cy) r=(dot_r) fill=(config.color) {
                title { (tip) }
            }
            @if is_x_tick(idx, len) {
                @let anchor = if len > 1 && idx == 0 {
                    "start"
                } else if len > 1 && idx + 1 == len {
                    "end"
                } else {
                    "middle"
                };
                text x=(cx)
                    y=(tick_y)
                    text-anchor=(anchor)
                    font-size="10"
                    fill="var(--ink-secondary)" {
                    (short_date(point.date))
                }
            }
        }
    }
}

fn render_endpoint_pill(
    bounds: PlotBounds,
    anchor_x: f64,
    anchor_y: f64,
    label_text: &str,
) -> Html {
    let width = (usize_to_f64(label_text.len()) * 6.5 + 10.0).max(36.0);
    let height = 16.0;
    let place_below = anchor_y < bounds.top + 20.0;
    let top = if place_below {
        (anchor_y + 8.0).min(bounds.top + bounds.height - height - 2.0)
    } else {
        (anchor_y - height - 6.0).max(2.0)
    };
    let left = (anchor_x - width + 4.0)
        .min(bounds.right - width)
        .max(bounds.left);

    html! {
        rect x=(format!("{left:.1}"))
            y=(format!("{top:.1}"))
            width=(format!("{width:.1}"))
            height="16"
            rx="3"
            fill="var(--surface-card)"
            stroke="var(--border-subtle)"
            stroke-width="1" {}
        text x=(format!("{:.1}", left + width / 2.0))
            y=(format!("{:.1}", top + 11.5))
            text-anchor="middle"
            font-size="10"
            font-weight="600"
            fill="var(--ink-primary)" {
            (label_text)
        }
    }
}

pub(super) fn render_axis_baseline(bounds: PlotBounds, top_label: &str, zero_label: &str) -> Html {
    let base_y = format!("{:.0}", bounds.top + bounds.height);
    let label_x = format!("{:.0}", bounds.left - 6.0);

    html! {
        line x1=(format!("{:.0}", bounds.left))
            y1=(base_y)
            x2=(format!("{:.0}", bounds.right))
            y2=(base_y)
            stroke="var(--border-strong)" {}
        text x=(label_x)
            y=(format!("{:.0}", bounds.top + 4.0))
            text-anchor="end"
            font-size="10"
            fill="var(--ink-secondary)" {
            (top_label)
        }
        text x=(label_x)
            y=(format!("{:.0}", bounds.top + bounds.height + 3.0))
            text-anchor="end"
            font-size="10"
            fill="var(--ink-secondary)" {
            (zero_label)
        }
    }
}

pub(super) fn render_data_disclosure(
    caption: &str,
    headers: &[DisclosureHeader],
    rows: &[Vec<String>],
) -> Html {
    html! {
        details class="data-disclosure" {
            summary { "View data table" }
            div class="table-scroll mt-2" tabindex="0" {
                table class="data-table" {
                    caption class="sr-only" { (caption) }
                    thead {
                        tr {
                            @for header in headers {
                                th scope="col" class=[header.num.then_some("num")] {
                                    (header.label)
                                }
                            }
                        }
                    }
                    tbody {
                        @for row in rows {
                            tr {
                                @for (header, cell) in headers.iter().zip(row.iter()) {
                                    td class=[header.num.then_some("num")] { (cell) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn is_x_tick(idx: usize, len: usize) -> bool {
    idx == 0 || idx + 1 == len || idx == len / 2
}

fn short_date(date: &str) -> &str {
    date.get(5..).unwrap_or(date)
}

fn format_cost_axis_usd(dollars: f64) -> String {
    if dollars == 0.0 {
        "$0".to_owned()
    } else if dollars.abs() < 0.01 {
        format!("${dollars:.4}")
    } else {
        format!("${dollars:.2}")
    }
}

fn format_dollars_value(dollars: f64) -> String {
    let rounded = (dollars * 10_000.0).round() / 10_000.0;
    if rounded < 0.0 {
        format!("-${:.4}", rounded.abs())
    } else {
        format!("${:.4}", rounded.abs())
    }
}

fn format_pct_axis(value: f64) -> String {
    format!("{:.0}%", value.round())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "chart series lengths fit comfortably within f64 exact integer range"
)]
pub(super) fn usize_to_f64(value: usize) -> f64 {
    value as f64
}
