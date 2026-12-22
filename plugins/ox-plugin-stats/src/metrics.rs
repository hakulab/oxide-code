//! Shared derived metrics, tool aggregates, and highlight rules for TUI and HTML reports.

use crate::db::{DailyActivity, StatsReport, ToolUsageSummary, u64_to_f64};
use crate::format::{format_duration_ms, format_pct};

pub(crate) fn ratio_pct(part: u64, total: u64) -> f64 {
    optional_ratio_pct(part, total).unwrap_or(0.0)
}

pub(crate) fn optional_ratio_pct(part: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| (u64_to_f64(part) / u64_to_f64(total)) * 100.0)
}

pub(crate) fn weighted_mean<T>(
    items: &[T],
    extract: impl Fn(&T) -> (u64, Option<f64>),
) -> Option<f64> {
    let (mut weight_sum, mut total) = (0u64, 0.0);
    for item in items {
        let (weight, value) = extract(item);
        if let Some(v) = value
            && weight > 0
        {
            weight_sum = weight_sum.saturating_add(weight);
            total += v * u64_to_f64(weight);
        }
    }
    (weight_sum > 0).then(|| total / u64_to_f64(weight_sum))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display durations tolerate f64 precision"
)]
pub(crate) fn i64_to_f64(value: i64) -> f64 {
    value as f64
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ToolTotals {
    pub(crate) calls: u64,
    pub(crate) errors: u64,
    pub(crate) error_pct: Option<f64>,
    pub(crate) avg_duration_ms: Option<f64>,
    pub(crate) max_duration_ms: Option<i64>,
    pub(crate) avg_output_bytes: Option<f64>,
}

pub(crate) fn summarize_tools(tools: &[ToolUsageSummary]) -> ToolTotals {
    let calls = tools
        .iter()
        .fold(0u64, |acc, tool| acc.saturating_add(tool.calls));
    let errors = tools
        .iter()
        .fold(0u64, |acc, tool| acc.saturating_add(tool.error_count));
    let max_duration_ms = tools.iter().filter_map(|tool| tool.max_duration_ms).max();

    ToolTotals {
        calls,
        errors,
        error_pct: optional_ratio_pct(errors, calls),
        avg_duration_ms: weighted_mean(tools, |tool| (tool.duration_samples, tool.avg_duration_ms)),
        max_duration_ms,
        avg_output_bytes: weighted_mean(tools, |tool| {
            (tool.output_bytes_samples, tool.avg_output_bytes)
        }),
    }
}

pub(crate) fn active_days_count(heatmap: &[DailyActivity]) -> u64 {
    u64::try_from(heatmap.iter().filter(|day| day.value > 0).count()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HighlightSeverity {
    Info,
    Warn,
    Danger,
}

impl HighlightSeverity {
    pub(crate) const fn badge_icon(self) -> &'static str {
        match self {
            Self::Info => "i",
            Self::Warn => "!",
            Self::Danger => "x",
        }
    }

    pub(crate) const fn badge_label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warn => "Warning",
            Self::Danger => "Alert",
        }
    }

    pub(crate) const fn card_class(self) -> &'static str {
        match self {
            Self::Info => "highlight-card highlight-info",
            Self::Warn => "highlight-card highlight-warn",
            Self::Danger => "highlight-card highlight-danger",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HighlightItem {
    pub(crate) severity: HighlightSeverity,
    pub(crate) category: &'static str,
    pub(crate) title: String,
    pub(crate) detail: String,
}

pub(crate) fn derive_highlights(report: &StatsReport) -> Vec<HighlightItem> {
    let error_rate_pct = optional_ratio_pct(report.usage.error_turns, report.usage.turns);
    let mut items = Vec::new();
    push_turn_error_highlight(report, error_rate_pct, &mut items);
    push_tool_highlights(report, &mut items);
    push_latency_and_cache_highlights(report, &mut items);

    if items.is_empty() && report.usage.turns > 0 {
        items.push(HighlightItem {
            severity: HighlightSeverity::Info,
            category: "Health",
            title: "Healthy usage window".to_owned(),
            detail: "No elevated error rates or latency anomalies detected in this window."
                .to_owned(),
        });
    }

    items
}

fn push_turn_error_highlight(
    report: &StatsReport,
    error_rate_pct: Option<f64>,
    items: &mut Vec<HighlightItem>,
) {
    let usage = &report.usage;
    if usage.error_turns == 0 {
        return;
    }
    let rate = error_rate_pct.unwrap_or(0.0);
    let severity = if rate >= 10.0 {
        HighlightSeverity::Danger
    } else {
        HighlightSeverity::Warn
    };
    items.push(HighlightItem {
        severity,
        category: "Reliability",
        title: format!("{} failed turns ({})", usage.error_turns, format_pct(rate)),
        detail: format!(
            "{} of {} recorded model turns ended in an error during this window.",
            usage.error_turns, usage.turns
        ),
    });
}

fn push_tool_highlights(report: &StatsReport, items: &mut Vec<HighlightItem>) {
    if let Some(tool) = report
        .tools
        .iter()
        .filter(|t| t.error_count > 0)
        .max_by(|a, b| {
            a.error_count
                .cmp(&b.error_count)
                .then_with(|| a.error_pct.total_cmp(&b.error_pct))
        })
    {
        let severity = if tool.error_pct >= 15.0 {
            HighlightSeverity::Danger
        } else {
            HighlightSeverity::Warn
        };
        items.push(HighlightItem {
            severity,
            category: "Tool Friction",
            title: format!(
                "{} had {} errors ({})",
                tool.tool_name,
                tool.error_count,
                format_pct(tool.error_pct)
            ),
            detail: format!(
                "Highest tool failure volume across {} invocations in this window.",
                tool.calls
            ),
        });
    }

    if let Some(slow_tool) = report
        .tools
        .iter()
        .filter(|t| t.avg_duration_ms.is_some())
        .max_by(|a, b| {
            a.avg_duration_ms
                .unwrap_or(0.0)
                .total_cmp(&b.avg_duration_ms.unwrap_or(0.0))
        })
    {
        let avg_ms = slow_tool.avg_duration_ms.unwrap_or(0.0);
        if avg_ms >= 2_000.0 || slow_tool.max_duration_ms.is_some_and(|max| max >= 10_000) {
            let max_note = slow_tool
                .max_duration_ms
                .map(|ms| format!(" (max {})", format_duration_ms(i64_to_f64(ms))))
                .unwrap_or_default();
            items.push(HighlightItem {
                severity: HighlightSeverity::Warn,
                category: "Tool Latency",
                title: format!(
                    "{} averaged {}{}",
                    slow_tool.tool_name,
                    format_duration_ms(avg_ms),
                    max_note
                ),
                detail: format!(
                    "Slowest tool by mean duration across {} timed calls.",
                    slow_tool.duration_samples
                ),
            });
        }
    }
}

fn push_latency_and_cache_highlights(report: &StatsReport, items: &mut Vec<HighlightItem>) {
    let usage = &report.usage;

    if let Some(avg_ms) = usage.avg_duration_ms {
        let slow_turn = avg_ms >= 10_000.0 || usage.avg_ttft_ms.is_some_and(|ttft| ttft >= 2_000.0);
        if slow_turn {
            let ttft_note = usage
                .avg_ttft_ms
                .map(|ttft| format!(" with {} average TTFT", format_duration_ms(ttft)))
                .unwrap_or_default();
            items.push(HighlightItem {
                severity: HighlightSeverity::Warn,
                category: "Latency",
                title: format!("Elevated turn latency ({})", format_duration_ms(avg_ms)),
                detail: format!(
                    "Average turn duration reached {}{}.",
                    format_duration_ms(avg_ms),
                    ttft_note
                ),
            });
        }
    }

    if let Some(hit_pct) = usage.cache_hit_pct {
        if hit_pct < 25.0 && usage.turns >= 5 {
            items.push(HighlightItem {
                severity: HighlightSeverity::Warn,
                category: "Prompt Cache",
                title: format!("Low cache hit rate ({})", format_pct(hit_pct)),
                detail: "Fewer than a quarter of prompt tokens were served from provider cache."
                    .to_owned(),
            });
        } else if hit_pct >= 60.0 {
            items.push(HighlightItem {
                severity: HighlightSeverity::Info,
                category: "Prompt Cache",
                title: format!("Strong cache hit rate ({})", format_pct(hit_pct)),
                detail: "Most prompt tokens were served from provider cache in this window."
                    .to_owned(),
            });
        }
    }
}
