//! Inline SVG trend charts and accessible data-table disclosures.

use std::fmt::Write as _;

use super::dom::HtmlWriter;
use crate::db::{DailyTrendPoint, u64_to_f64};
use crate::format::{format_cost_axis_usd, format_int, format_pct, format_tokens};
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

struct DisclosureHeader {
    label: &'static str,
    num: bool,
}

pub(super) fn render_trends(w: &mut HtmlWriter, trends: &[DailyTrendPoint]) {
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

    w.el(
        "section",
        &[
            ("class", "report-section"),
            ("aria-labelledby", "trends-heading"),
        ],
        |w| {
            w.text_el(
                "h2",
                &[("id", "trends-heading"), ("class", "section-heading")],
                "Daily trends",
            );
            w.el("div", &[("class", "charts-grid")], |w| {
                render_tokens_chart(w, trends);
                render_line_chart(
                    w,
                    &LineChartConfig {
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
                    },
                );
                render_line_chart(
                    w,
                    &LineChartConfig {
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
                    },
                );
            });
        },
    );
}

fn render_tokens_chart(w: &mut HtmlWriter, trends: &[DailyTrendPoint]) {
    w.el("div", &[("class", "chart-card")], |w| {
        w.text_el("h3", &[("class", "chart-title")], "Daily token volume");

        let Some(peak) = trends
            .iter()
            .fold(None, |best: Option<&DailyTrendPoint>, d| {
                Some(match best {
                    Some(prev) if d.total_tokens() < prev.total_tokens() => prev,
                    _ => d,
                })
            })
        else {
            w.text_el(
                "div",
                &[("class", "chart-empty")],
                "No daily token activity recorded in this timeframe.",
            );
            return;
        };

        let peak_tokens = format_tokens(peak.total_tokens());
        let takeaway = format!(
            "Peak day {} reached {peak_tokens} tokens (axis starts at 0).",
            peak.date
        );
        w.text_el("p", &[("class", "chart-takeaway")], &takeaway);

        w.el("div", &[("class", "chart-legend")], |w| {
            for series in TOKEN_SERIES {
                w.el("span", &[("class", "chart-legend-item")], |w| {
                    w.leaf_el(
                        "span",
                        &[
                            ("class", "legend-swatch"),
                            ("style", series.swatch_style),
                            ("aria-hidden", "true"),
                        ],
                    );
                    w.text_el("span", &[], series.label);
                });
            }
        });

        render_tokens_svg(w, trends, peak);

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
        render_data_disclosure(w, "Daily token counts by bucket (tokens)", &headers, &rows);
    });
}

fn render_tokens_svg(w: &mut HtmlWriter, trends: &[DailyTrendPoint], peak: &DailyTrendPoint) {
    const WIDTH: f64 = 380.0;
    const HEIGHT: f64 = 176.0;
    const PAD_L: f64 = 48.0;
    const PAD_R: f64 = 12.0;
    const PAD_T: f64 = 16.0;
    const PAD_B: f64 = 26.0;
    const PLOT_W: f64 = WIDTH - PAD_L - PAD_R;
    const PLOT_H: f64 = HEIGHT - PAD_T - PAD_B;

    let max_val = trends
        .iter()
        .map(DailyTrendPoint::total_tokens)
        .max()
        .unwrap_or(1)
        .max(1);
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

    w.el(
        "svg",
        &[
            ("class", "chart-svg"),
            ("viewBox", "0 0 380 176"),
            ("role", "img"),
            ("aria-labelledby", "tokens-chart-title tokens-chart-desc"),
        ],
        |w| {
            w.text_el(
                "title",
                &[("id", "tokens-chart-title")],
                "Daily token volume stacked bar chart",
            );
            w.text_el("desc", &[("id", "tokens-chart-desc")], &desc);
            render_axis_baseline(w, PAD_L, WIDTH - PAD_R, PAD_T, PLOT_H, &max_label, "0");

            for (idx, day) in trends.iter().enumerate() {
                let x = PAD_L + usize_to_f64(idx) * slot_w + (slot_w - bar_w) / 2.0;
                let mut y_cursor = PAD_T + PLOT_H;
                for series in TOKEN_SERIES {
                    let val = (series.extract)(day);
                    if val == 0 {
                        continue;
                    }
                    let h = (u64_to_f64(val) / max_val_f) * PLOT_H;
                    y_cursor -= h;
                    let x_str = format!("{x:.1}");
                    let y_str = format!("{y_cursor:.1}");
                    let w_str = format!("{bar_w:.1}");
                    let h_str = format!("{:.1}", h.max(0.5));
                    let tip = format!("{} {}: {}", day.date, series.label, format_int(val));
                    w.el(
                        "rect",
                        &[
                            ("x", &x_str),
                            ("y", &y_str),
                            ("width", &w_str),
                            ("height", &h_str),
                            ("fill", series.color),
                        ],
                        |w| {
                            w.text_el("title", &[], &tip);
                        },
                    );
                }

                if is_x_tick(idx, len) {
                    let tx = format!("{:.1}", x + bar_w / 2.0);
                    let ty = format!("{:.0}", HEIGHT - 8.0);
                    w.text_el(
                        "text",
                        &[
                            ("x", &tx),
                            ("y", &ty),
                            ("text-anchor", "middle"),
                            ("font-size", "10"),
                            ("fill", "var(--ink-secondary)"),
                        ],
                        short_date(&day.date),
                    );
                }
            }
        },
    );
}

fn render_line_chart(w: &mut HtmlWriter, config: &LineChartConfig<'_>) {
    w.el("div", &[("class", "chart-card")], |w| {
        w.text_el("h3", &[("class", "chart-title")], config.title);

        let Some(latest) = config.points.last() else {
            w.text_el("div", &[("class", "chart-empty")], config.empty_text);
            return;
        };

        let takeaway = format!(
            "Latest ({}): {} across {} days.",
            latest.date,
            (config.format_value)(latest.value),
            config.points.len()
        );
        w.text_el("p", &[("class", "chart-takeaway")], &takeaway);

        render_line_svg(w, config);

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
        render_data_disclosure(w, config.caption_text, &headers, &rows);
    });
}

fn render_line_svg(w: &mut HtmlWriter, config: &LineChartConfig<'_>) {
    const WIDTH: f64 = 380.0;
    const HEIGHT: f64 = 184.0;
    const PAD_L: f64 = 56.0;
    const PAD_R: f64 = 16.0;
    const PAD_T: f64 = 24.0;
    const PAD_B: f64 = 26.0;
    const PLOT_W: f64 = WIDTH - PAD_L - PAD_R;
    const PLOT_H: f64 = HEIGHT - PAD_T - PAD_B;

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

    w.el(
        "svg",
        &[
            ("class", "chart-svg"),
            ("viewBox", "0 0 380 184"),
            ("role", "img"),
            ("aria-labelledby", &labelled_by),
        ],
        |w| {
            w.text_el("title", &[("id", &title_id)], config.title);
            w.text_el("desc", &[("id", &desc_id)], config.desc);
            render_axis_baseline(
                w,
                PAD_L,
                WIDTH - PAD_R,
                PAD_T,
                PLOT_H,
                &top_axis,
                &zero_axis,
            );

            render_line_series(w, config, &coords, HEIGHT);

            if let Some(&(last_x, last_y, last_point)) = coords.last() {
                let label_text = (config.format_value)(last_point.value);
                render_endpoint_pill(
                    w,
                    last_x,
                    last_y,
                    PAD_L,
                    WIDTH - PAD_R,
                    PAD_T,
                    PLOT_H,
                    &label_text,
                );
            }
        },
    );
}

fn render_line_series(
    w: &mut HtmlWriter,
    config: &LineChartConfig<'_>,
    coords: &[(f64, f64, &LinePoint<'_>)],
    height: f64,
) {
    let len = coords.len();
    if len > 1 {
        let mut path_d = String::with_capacity(len * 14);
        for (idx, &(x, y, _)) in coords.iter().enumerate() {
            if idx > 0 {
                path_d.push(' ');
            }
            let cmd = if idx == 0 { 'M' } else { 'L' };
            _ = write!(path_d, "{cmd} {x:.1} {y:.1}");
        }
        w.leaf_el(
            "path",
            &[
                ("d", &path_d),
                ("fill", "none"),
                ("stroke", config.color),
                ("stroke-width", "2.2"),
            ],
        );
    }

    let dot_r = if len > 24 { "2.5" } else { "3.5" };
    let tick_y = format!("{:.0}", height - 8.0);
    for (idx, &(x, y, point)) in coords.iter().enumerate() {
        let cx = format!("{x:.1}");
        let cy = format!("{y:.1}");
        let tip = format!("{}: {}", point.date, (config.format_value)(point.value));
        w.el(
            "circle",
            &[
                ("cx", &cx),
                ("cy", &cy),
                ("r", dot_r),
                ("fill", config.color),
            ],
            |w| {
                w.text_el("title", &[], &tip);
            },
        );

        if is_x_tick(idx, len) {
            let anchor = if len > 1 && idx == 0 {
                "start"
            } else if len > 1 && idx + 1 == len {
                "end"
            } else {
                "middle"
            };
            w.text_el(
                "text",
                &[
                    ("x", &cx),
                    ("y", &tick_y),
                    ("text-anchor", anchor),
                    ("font-size", "10"),
                    ("fill", "var(--ink-secondary)"),
                ],
                short_date(point.date),
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "SVG endpoint pill placement requires explicit plot bounds and anchor coordinates"
)]
fn render_endpoint_pill(
    w: &mut HtmlWriter,
    anchor_x: f64,
    anchor_y: f64,
    plot_left: f64,
    plot_right: f64,
    plot_top: f64,
    plot_height: f64,
    label_text: &str,
) {
    let width = (usize_to_f64(label_text.len()) * 6.5 + 10.0).max(36.0);
    let height = 16.0;
    let place_below = anchor_y < plot_top + 20.0;
    let top = if place_below {
        (anchor_y + 8.0).min(plot_top + plot_height - height - 2.0)
    } else {
        (anchor_y - height - 6.0).max(2.0)
    };
    let left = (anchor_x - width + 4.0)
        .min(plot_right - width)
        .max(plot_left);
    let rect_left = format!("{left:.1}");
    let rect_top = format!("{top:.1}");
    let rect_width = format!("{width:.1}");
    let text_center = format!("{:.1}", left + width / 2.0);
    let text_baseline = format!("{:.1}", top + 11.5);

    w.leaf_el(
        "rect",
        &[
            ("x", &rect_left),
            ("y", &rect_top),
            ("width", &rect_width),
            ("height", "16"),
            ("rx", "3"),
            ("fill", "var(--surface-card)"),
            ("stroke", "var(--border-subtle)"),
            ("stroke-width", "1"),
        ],
    );
    w.text_el(
        "text",
        &[
            ("x", &text_center),
            ("y", &text_baseline),
            ("text-anchor", "middle"),
            ("font-size", "10"),
            ("font-weight", "600"),
            ("fill", "var(--ink-primary)"),
        ],
        label_text,
    );
}

fn render_axis_baseline(
    w: &mut HtmlWriter,
    x1: f64,
    x2: f64,
    pad_t: f64,
    plot_h: f64,
    top_label: &str,
    zero_label: &str,
) {
    let x1_s = format!("{x1:.0}");
    let x2_s = format!("{x2:.0}");
    let base_y_s = format!("{:.0}", pad_t + plot_h);
    let label_x = format!("{:.0}", x1 - 6.0);
    let top_y = format!("{:.0}", pad_t + 4.0);
    let zero_y = format!("{:.0}", pad_t + plot_h + 3.0);

    w.leaf_el(
        "line",
        &[
            ("x1", &x1_s),
            ("y1", &base_y_s),
            ("x2", &x2_s),
            ("y2", &base_y_s),
            ("stroke", "var(--border-strong)"),
        ],
    );
    w.text_el(
        "text",
        &[
            ("x", &label_x),
            ("y", &top_y),
            ("text-anchor", "end"),
            ("font-size", "10"),
            ("fill", "var(--ink-secondary)"),
        ],
        top_label,
    );
    w.text_el(
        "text",
        &[
            ("x", &label_x),
            ("y", &zero_y),
            ("text-anchor", "end"),
            ("font-size", "10"),
            ("fill", "var(--ink-secondary)"),
        ],
        zero_label,
    );
}

fn render_data_disclosure(
    w: &mut HtmlWriter,
    caption: &str,
    headers: &[DisclosureHeader],
    rows: &[Vec<String>],
) {
    w.el("details", &[("class", "data-disclosure")], |w| {
        w.text_el("summary", &[], "View data table");
        w.el(
            "div",
            &[("class", "table-scroll mt-2"), ("tabindex", "0")],
            |w| {
                w.el("table", &[("class", "data-table")], |w| {
                    w.text_el("caption", &[("class", "sr-only")], caption);
                    w.el("thead", &[], |w| {
                        w.el("tr", &[], |w| {
                            for header in headers {
                                let cls = header.num.then_some("num");
                                w.text_el_opt(
                                    "th",
                                    &[("scope", Some("col")), ("class", cls)],
                                    header.label,
                                );
                            }
                        });
                    });
                    w.el("tbody", &[], |w| {
                        for row in rows {
                            w.el("tr", &[], |w| {
                                for (header, cell) in headers.iter().zip(row.iter()) {
                                    let cls = header.num.then_some("num");
                                    w.text_el_opt("td", &[("class", cls)], cell);
                                }
                            });
                        }
                    });
                });
            },
        );
    });
}

fn is_x_tick(idx: usize, len: usize) -> bool {
    idx == 0 || idx + 1 == len || idx == len / 2
}

fn short_date(date: &str) -> &str {
    date.get(5..).unwrap_or(date)
}

fn format_dollars_value(dollars: f64) -> String {
    if dollars < 0.0 {
        format!("-${:.4}", dollars.abs())
    } else {
        format!("${dollars:.4}")
    }
}

fn format_pct_axis(value: f64) -> String {
    format!("{:.0}%", value.round())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "chart series lengths fit comfortably within f64 exact integer range"
)]
fn usize_to_f64(value: usize) -> f64 {
    value as f64
}
