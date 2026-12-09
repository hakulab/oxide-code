//! Markdown table and currency formatting for usage reports.

use std::fmt::Write as _;

use crate::db::{StatsRange, UsageSummary};

/// Renders a [`UsageSummary`] for `range` as a Markdown report.
pub fn format_usage_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = range.label();
    let mut out = String::new();
    _ = writeln!(out, "## Usage Summary ({heading})\n");

    if summary.turns == 0 {
        out.push_str("No usage events recorded for this period.\n");
        return out;
    }

    let total_cost = format_cost_usd(summary.cost_micros);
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
        let cost = format_cost_usd(row.cost_micros);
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

fn format_cost_usd(cost_micros: i64) -> String {
    let sign = if cost_micros < 0 { "-" } else { "" };
    let abs = cost_micros.unsigned_abs();
    let dollars = abs / 1_000_000;
    let frac = (abs % 1_000_000) / 100;
    format!("{sign}${dollars}.{frac:04}")
}

#[cfg(test)]
mod tests {
    use super::format_usage_markdown;
    use crate::db::{StatsRange, UsageSummary};

    #[test]
    fn format_usage_markdown_handles_empty_summary() {
        let rendered = format_usage_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(rendered.contains("Last 24 Hours"));
        assert!(rendered.contains("No usage events recorded"));
    }
}
