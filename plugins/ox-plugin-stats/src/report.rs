//! Markdown table and compact metric formatting for usage reports and views.

use std::fmt::Write as _;

use crate::db::{StatsRange, UsageSummary, u64_to_f64};

/// Renders a [`UsageSummary`] for `range` as a Markdown report.
pub fn format_usage_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = range.label();
    let mut out = String::new();
    _ = writeln!(out, "## Usage Summary ({heading})\n");

    if summary.turns == 0 {
        out.push_str("No usage events recorded for this period.\n");
        return out;
    }

    let total_cost = summary
        .cost_micros
        .map_or_else(|| "--".to_owned(), format_cost_usd);
    _ = writeln!(
        out,
        "| Model | Turns | Input | Output | Cache Read | Cache Write | Est. Cost |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");

    for row in &summary.by_model {
        let model = &row.model;
        let turns = row.turns;
        let input = row.input_tokens;
        let output = row.output_tokens;
        let cache_read = row.cache_read_tokens;
        let cache_write = row.cache_write_tokens;
        let cost = row
            .cost_micros
            .map_or_else(|| "--".to_owned(), format_cost_usd);
        _ = writeln!(
            out,
            "| `{model}` | {turns} | {input} | {output} | {cache_read} | {cache_write} | {cost} |"
        );
    }

    let turns = summary.turns;
    let input = summary.input_tokens;
    let output = summary.output_tokens;
    let cache_read = summary.cache_read_tokens;
    let cache_write = summary.cache_write_tokens;
    _ = writeln!(
        out,
        "| **Total** | **{turns}** | **{input}** | **{output}** | **{cache_read}** | **{cache_write}** | **{total_cost}** |"
    );

    out
}

pub(crate) fn format_cost_usd(cost_micros: i64) -> String {
    let sign = if cost_micros < 0 { "-" } else { "" };
    let abs = cost_micros.unsigned_abs();
    let dollars = abs / 1_000_000;
    let frac = (abs % 1_000_000) / 100;
    format!("{sign}${dollars}.{frac:04}")
}

pub(crate) fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        format!("{:.2}B", u64_to_f64(tokens) / 1_000_000_000.0)
    } else if tokens >= 1_000_000 {
        format!("{:.2}M", u64_to_f64(tokens) / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", u64_to_f64(tokens) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub(crate) fn format_duration_ms(ms: f64) -> String {
    if ms >= 60_000.0 {
        let total_secs = (ms / 1_000.0).round();
        let mins = (total_secs / 60.0).floor();
        let secs = total_secs - mins * 60.0;
        format!("{mins:.0}m {secs:.0}s")
    } else if ms >= 1_000.0 {
        format!("{:.2}s", ms / 1_000.0)
    } else {
        format!("{ms:.0}ms")
    }
}

pub(crate) fn format_bytes(bytes: f64) -> String {
    if bytes >= 1_048_576.0 {
        format!("{:.1} MB", bytes / 1_048_576.0)
    } else if bytes >= 1_024.0 {
        format!("{:.1} KB", bytes / 1_024.0)
    } else {
        format!("{bytes:.0} B")
    }
}

pub(crate) fn format_pct(pct: f64) -> String {
    format!("{pct:.1}%")
}

#[cfg(test)]
mod tests {
    use super::{
        format_bytes, format_cost_usd, format_duration_ms, format_tokens, format_usage_markdown,
    };
    use crate::db::{StatsRange, UsageSummary};

    #[test]
    fn format_usage_markdown_handles_empty_summary() {
        let rendered = format_usage_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(rendered.contains("Last 24 Hours"));
        assert!(rendered.contains("No usage events recorded"));
    }

    #[test]
    fn compact_formatters_scale_units() {
        assert_eq!(format_cost_usd(12_500), "$0.0125");
        assert_eq!(format_tokens(850), "850");
        assert_eq!(format_tokens(42_500), "42.5K");
        assert_eq!(format_tokens(1_250_000), "1.25M");
        assert_eq!(format_duration_ms(420.0), "420ms");
        assert_eq!(format_duration_ms(1_450.0), "1.45s");
        assert_eq!(format_duration_ms(119_600.0), "2m 0s");
        assert_eq!(format_duration_ms(125_000.0), "2m 5s");
        assert_eq!(format_bytes(512.0), "512 B");
        assert_eq!(format_bytes(1_536.0), "1.5 KB");
        assert_eq!(format_bytes(2_097_152.0), "2.0 MB");
    }
}
