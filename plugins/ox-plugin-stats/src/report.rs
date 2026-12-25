//! Markdown table rendering for `/stats --plain` usage reports.

use std::fmt::Write as _;

use crate::db::{StatsRange, UsageSummary};
use crate::format::{format_cache_hit, format_cost_usd, format_opt};

/// Renders a [`UsageSummary`] for `range` as a Markdown report.
pub fn format_usage_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = range.label();
    let mut out = String::new();
    _ = writeln!(out, "## Usage Summary ({heading})\n");

    if summary.turns == 0 {
        out.push_str("No usage events recorded for this period.\n");
        return out;
    }

    let total_cache_hit = format_cache_hit(
        summary.cache_hit_pct,
        summary.input_tokens,
        summary.cache_read_tokens,
        summary.cache_write_tokens,
    );
    let total_cost = format_opt(summary.cost_micros, format_cost_usd);
    _ = writeln!(
        out,
        "| Model | Turns | Input | Output | Cache Read | Cache Write | Cache Hit | Est. Cost |"
    );
    _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );

    for row in &summary.by_model {
        let model = &row.model;
        let turns = row.turns;
        let input = row.input_tokens;
        let output = row.output_tokens;
        let cache_read = row.cache_read_tokens;
        let cache_write = row.cache_write_tokens;
        let cache_hit = format_cache_hit(
            row.cache_hit_pct,
            row.input_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        );
        let cost = format_opt(row.cost_micros, format_cost_usd);
        _ = writeln!(
            out,
            "| `{model}` | {turns} | {input} | {output} | {cache_read} | {cache_write} | {cache_hit} | {cost} |"
        );
    }

    let turns = summary.turns;
    let input = summary.input_tokens;
    let output = summary.output_tokens;
    let cache_read = summary.cache_read_tokens;
    let cache_write = summary.cache_write_tokens;
    _ = writeln!(
        out,
        "| **Total** | **{turns}** | **{input}** | **{output}** | **{cache_read}** | **{cache_write}** | **{total_cache_hit}** | **{total_cost}** |"
    );

    out
}

#[cfg(test)]
mod tests {
    use super::format_usage_markdown;
    use crate::db::{ModelUsageSummary, StatsRange, UsageSummary};

    #[test]
    fn format_usage_markdown_renders_populated_summary_table() {
        let summary = UsageSummary {
            turns: 3,
            input_tokens: 1_500,
            output_tokens: 750,
            cache_read_tokens: 3_000,
            cache_write_tokens: 200,
            cost_micros: Some(12_500),
            priced_turns: 2,
            by_model: vec![
                ModelUsageSummary {
                    model: "test-model".to_owned(),
                    turns: 2,
                    error_turns: 0,
                    share_pct: 75.0,
                    input_tokens: 1_000,
                    output_tokens: 500,
                    cache_read_tokens: 3_000,
                    cache_write_tokens: 200,
                    cache_hit_pct: None,
                    output_tps: None,
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: Some(12_500),
                    priced_turns: 2,
                },
                ModelUsageSummary {
                    model: "test-model-alt".to_owned(),
                    turns: 1,
                    error_turns: 0,
                    share_pct: 25.0,
                    input_tokens: 500,
                    output_tokens: 250,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cache_hit_pct: None,
                    output_tps: None,
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: None,
                    priced_turns: 0,
                },
            ],
            ..UsageSummary::default()
        };

        insta::assert_snapshot!(
            format_usage_markdown(StatsRange::Week, &summary),
            @"
        ## Usage Summary (Last 7 Days)

        | Model | Turns | Input | Output | Cache Read | Cache Write | Cache Hit | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
        | `test-model` | 2 | 1000 | 500 | 3000 | 200 | 71.4% | $0.0125 |
        | `test-model-alt` | 1 | 500 | 250 | 0 | 0 | 0.0% | -- |
        | **Total** | **3** | **1500** | **750** | **3000** | **200** | **63.8%** | **$0.0125** |
        "
        );
    }

    #[test]
    fn format_usage_markdown_handles_empty_summary() {
        let rendered = format_usage_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(rendered.contains("Last 24 Hours"));
        assert!(rendered.contains("No usage events recorded"));
    }
}
