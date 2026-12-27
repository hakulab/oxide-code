//! Shared derived metrics and tool aggregates for TUI and HTML reports.

use crate::db::{DailyActivity, DailyTrendPoint, ToolUsageSummary};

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
    reason = "display percentages, token shares, and throughput rates tolerate f64 precision"
)]
pub(crate) fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display durations and USD conversions tolerate f64 precision"
)]
pub(crate) fn i64_to_f64(value: i64) -> f64 {
    value as f64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "chart series lengths fit comfortably within f64 exact integer range"
)]
pub(crate) fn usize_to_f64(value: usize) -> f64 {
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

pub(crate) fn range_active_days_count(daily_trends: &[DailyTrendPoint]) -> u64 {
    u64::try_from(daily_trends.iter().filter(|day| day.turns > 0).count()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{ToolTotals, active_days_count, summarize_tools, weighted_mean};
    use crate::db::{DailyActivity, ToolUsageSummary};

    #[test]
    fn summarize_tools_weights_samples_and_ignores_none_or_zero_weights() {
        let tools = [
            tool(
                "bash",
                10,
                2,
                (Some(100.0), Some(500), 1),
                (Some(1024.0), 2),
            ),
            tool("read", 5, 1, (Some(400.0), Some(1200), 3), (None, 5)),
            tool("grep", 5, 0, (Some(999.0), None, 0), (Some(2048.0), 2)),
        ];

        let totals = summarize_tools(&tools);
        assert_eq!(totals.calls, 20);
        assert_eq!(totals.errors, 3);
        assert_eq!(totals.error_pct, Some(15.0));
        assert_eq!(totals.avg_duration_ms, Some(325.0));
        assert_eq!(totals.max_duration_ms, Some(1200));
        assert_eq!(totals.avg_output_bytes, Some(1536.0));
    }

    #[test]
    fn summarize_tools_handles_empty_slice() {
        assert_eq!(
            summarize_tools(&[]),
            ToolTotals {
                calls: 0,
                errors: 0,
                error_pct: None,
                avg_duration_ms: None,
                max_duration_ms: None,
                avg_output_bytes: None,
            }
        );
    }

    #[test]
    fn weighted_mean_returns_none_when_all_weights_zero_or_values_missing() {
        let items = [(0u64, Some(10.0)), (5u64, None)];
        assert_eq!(weighted_mean(&items, |&pair| pair), None);
    }

    #[test]
    fn active_days_count_ignores_zero_value_days() {
        let heatmap = [
            DailyActivity {
                date: "2026-12-01".to_owned(),
                value: 0,
                level: 0,
            },
            DailyActivity {
                date: "2026-12-02".to_owned(),
                value: 42,
                level: 1,
            },
            DailyActivity {
                date: "2026-12-03".to_owned(),
                value: 0,
                level: 0,
            },
        ];
        assert_eq!(active_days_count(&heatmap), 1);
    }

    fn tool(
        name: &str,
        calls: u64,
        error_count: u64,
        duration: (Option<f64>, Option<i64>, u64),
        output_bytes: (Option<f64>, u64),
    ) -> ToolUsageSummary {
        ToolUsageSummary {
            tool_name: name.to_owned(),
            calls,
            share_pct: 0.0,
            error_count,
            error_pct: 0.0,
            avg_duration_ms: duration.0,
            max_duration_ms: duration.1,
            duration_samples: duration.2,
            avg_output_bytes: output_bytes.0,
            output_bytes_samples: output_bytes.1,
        }
    }
}
