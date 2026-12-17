//! Markdown formatting for the built-in `/context` token breakdown overlay.

use std::fmt::Write as _;

use ox_core::plugin::SessionContextSnapshot;

struct ContextBreakdown {
    instructions: u64,
    skills: u64,
    tools_and_mcp: u64,
    compaction_summary: u64,
    conversation: u64,
    used: u64,
    window: Option<u64>,
    share_denom: u64,
}

impl ContextBreakdown {
    fn from_snapshot(snapshot: &SessionContextSnapshot) -> Self {
        let instructions = if snapshot.instructions_tokens == 0
            && snapshot.skills_tokens == 0
            && snapshot.mcp_index_tokens == 0
            && snapshot.system_tokens > 0
        {
            snapshot.system_tokens
        } else {
            snapshot.instructions_tokens
        };
        let skills = snapshot.skills_tokens;
        let tools_and_mcp = snapshot
            .tool_schema_tokens
            .saturating_add(snapshot.mcp_index_tokens);
        let compaction_summary = snapshot.compaction_summary_tokens;
        let conversation = snapshot
            .user_tokens
            .saturating_add(snapshot.assistant_tokens)
            .saturating_add(snapshot.tool_output_tokens)
            .saturating_add(snapshot.reasoning_tokens)
            .saturating_add(snapshot.attachment_tokens);

        let estimated_used = instructions
            .saturating_add(skills)
            .saturating_add(tools_and_mcp)
            .saturating_add(compaction_summary)
            .saturating_add(conversation);
        let used = if snapshot.latest_context_tokens > 0 {
            snapshot.latest_context_tokens
        } else {
            estimated_used
        };
        let window = snapshot.context_window.filter(|&w| w > 0);
        let share_denom = window.unwrap_or(used);

        Self {
            instructions,
            skills,
            tools_and_mcp,
            compaction_summary,
            conversation,
            used,
            window,
            share_denom,
        }
    }

    fn format_share(&self, tokens: u64) -> String {
        if self.share_denom == 0 {
            "--".to_owned()
        } else {
            format!("{:.1}%", ratio_pct(tokens, self.share_denom))
        }
    }
}

pub(crate) fn format_context_breakdown_markdown(snapshot: &SessionContextSnapshot) -> String {
    let breakdown = ContextBreakdown::from_snapshot(snapshot);
    let mut out = String::new();

    write_context_header(&mut out, snapshot, &breakdown);
    write_context_table(&mut out, &breakdown);
    write_prompt_cache_summary(&mut out, snapshot);

    out
}

fn write_context_header(
    out: &mut String,
    snapshot: &SessionContextSnapshot,
    breakdown: &ContextBreakdown,
) {
    let model = &snapshot.model;
    if let Some(provider) = snapshot.provider.as_deref() {
        _ = writeln!(out, "**Model**: `{model}` ({provider})");
    } else {
        _ = writeln!(out, "**Model**: `{model}`");
    }

    if let Some(window) = breakdown.window {
        let used_fmt = format_tokens(breakdown.used);
        let window_fmt = format_tokens(window);
        let fill_pct = ratio_pct(breakdown.used, window);
        _ = writeln!(
            out,
            "**Context**: {used_fmt} / {window_fmt} ({fill_pct:.1}%)"
        );
    } else {
        let used_fmt = format_tokens(breakdown.used);
        _ = writeln!(out, "**Context**: {used_fmt} tokens (window unknown)");
    }

    let effective_pct = match (snapshot.compaction_threshold_tokens, breakdown.window) {
        (Some(threshold), Some(window)) => {
            Some(ratio_pct(threshold, window).clamp(0.0, 100.0).round())
        }
        _ => snapshot.auto_compact_threshold_pct.map(f64::from),
    };

    match (snapshot.compaction_threshold_tokens, effective_pct) {
        (Some(threshold), Some(pct)) => {
            let threshold_fmt = format_tokens(threshold);
            if breakdown.used >= threshold {
                _ = writeln!(
                    out,
                    "**Auto-compact**: {threshold_fmt} ({pct:.0}%, at threshold)"
                );
            } else {
                let headroom_fmt = format_tokens(threshold.saturating_sub(breakdown.used));
                _ = writeln!(
                    out,
                    "**Auto-compact**: {threshold_fmt} ({pct:.0}%, {headroom_fmt} headroom)"
                );
            }
        }
        (Some(threshold), None) => {
            let threshold_fmt = format_tokens(threshold);
            if breakdown.used >= threshold {
                _ = writeln!(out, "**Auto-compact**: {threshold_fmt} (at threshold)");
            } else {
                let headroom_fmt = format_tokens(threshold.saturating_sub(breakdown.used));
                _ = writeln!(
                    out,
                    "**Auto-compact**: {threshold_fmt} ({headroom_fmt} headroom)"
                );
            }
        }
        (None, Some(pct)) => {
            _ = writeln!(out, "**Auto-compact**: {pct:.0}% of context window");
        }
        (None, None) => {
            _ = writeln!(out, "**Auto-compact**: disabled");
        }
    }
}

fn write_context_table(out: &mut String, breakdown: &ContextBreakdown) {
    out.push('\n');
    _ = writeln!(out, "| Category | Tokens | Share |");
    _ = writeln!(out, "| --- | ---: | ---: |");
    for (label, tokens) in [
        ("System prompt & AGENTS.md", breakdown.instructions),
        ("Skills", breakdown.skills),
        ("Tool schemas & MCP index", breakdown.tools_and_mcp),
        ("Compaction summary", breakdown.compaction_summary),
        ("Conversation turns", breakdown.conversation),
    ] {
        let tokens_fmt = format_tokens(tokens);
        let share_fmt = breakdown.format_share(tokens);
        _ = writeln!(out, "| {label} | {tokens_fmt} | {share_fmt} |");
    }

    if let Some(window) = breakdown.window {
        let free = window.saturating_sub(breakdown.used);
        let free_fmt = format_tokens(free);
        let free_share = breakdown.format_share(free);
        let used_fmt = format_tokens(breakdown.used);
        let used_share = breakdown.format_share(breakdown.used);
        _ = writeln!(out, "| Free space | {free_fmt} | {free_share} |");
        _ = writeln!(out, "| **Total** | **{used_fmt}** | **{used_share}** |");
    } else {
        let used_fmt = format_tokens(breakdown.used);
        _ = writeln!(out, "| Free space | -- | -- |");
        _ = writeln!(out, "| **Total** | **{used_fmt}** | **--** |");
    }
}

fn write_prompt_cache_summary(out: &mut String, snapshot: &SessionContextSnapshot) {
    if snapshot.session_cache_read_tokens == 0 && snapshot.session_cache_write_tokens == 0 {
        return;
    }

    let total_prompt = snapshot
        .session_input_tokens
        .saturating_add(snapshot.session_cache_read_tokens)
        .saturating_add(snapshot.session_cache_write_tokens);
    let hit_pct = ratio_pct(snapshot.session_cache_read_tokens, total_prompt);
    let read_fmt = format_tokens(snapshot.session_cache_read_tokens);
    let write_fmt = format_tokens(snapshot.session_cache_write_tokens);
    let input_fmt = format_tokens(snapshot.session_input_tokens);
    _ = writeln!(
        out,
        "\n**Prompt cache**: {hit_pct:.1}% hit ({read_fmt} read, {write_fmt} write, {input_fmt} uncached)"
    );
}

fn format_tokens(tokens: u64) -> String {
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

fn ratio_pct(numerator: u64, denominator: u64) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        (u64_to_f64(numerator) / u64_to_f64(denominator)) * 100.0
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "context breakdown token percentages and compact K/M/B labels are display-only f64 values"
)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use ox_core::plugin::SessionContextSnapshot;
    use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};

    use super::format_context_breakdown_markdown;

    #[test]
    fn context_breakdown_markdown_covers_populated_estimated_near_limit_and_unknown_window() {
        let populated = SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: Some(TEST_PROVIDER.to_owned()),
            context_window: Some(200_000),
            latest_context_tokens: 48_000,
            auto_compact_threshold_pct: Some(80),
            compaction_threshold_tokens: Some(160_000),
            instructions_tokens: 3_200,
            skills_tokens: 1_800,
            mcp_index_tokens: 1_000,
            tool_schema_tokens: 5_000,
            compaction_summary_tokens: 2_000,
            user_tokens: 8_000,
            assistant_tokens: 14_000,
            tool_output_tokens: 10_000,
            reasoning_tokens: 2_500,
            attachment_tokens: 500,
            ..SessionContextSnapshot::default()
        };

        let pre_turn_estimated = SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: Some(TEST_PROVIDER.to_owned()),
            context_window: Some(100_000),
            latest_context_tokens: 0,
            auto_compact_threshold_pct: Some(80),
            compaction_threshold_tokens: Some(80_000),
            system_tokens: 2_500,
            tool_schema_tokens: 1_500,
            ..SessionContextSnapshot::default()
        };

        let near_limit_with_cache = SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: Some(TEST_PROVIDER.to_owned()),
            context_window: Some(100_000),
            latest_context_tokens: 85_000,
            auto_compact_threshold_pct: Some(80),
            compaction_threshold_tokens: Some(80_000),
            instructions_tokens: 5_000,
            skills_tokens: 2_000,
            tool_schema_tokens: 8_000,
            user_tokens: 30_000,
            assistant_tokens: 40_000,
            session_input_tokens: 20_000,
            session_cache_read_tokens: 70_000,
            session_cache_write_tokens: 10_000,
            ..SessionContextSnapshot::default()
        };

        let unknown_window = SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: None,
            context_window: None,
            latest_context_tokens: 12_500,
            auto_compact_threshold_pct: None,
            compaction_threshold_tokens: None,
            instructions_tokens: 2_500,
            user_tokens: 4_000,
            assistant_tokens: 6_000,
            ..SessionContextSnapshot::default()
        };

        let matrix = [
            ("populated", &populated),
            ("pre-turn estimated", &pre_turn_estimated),
            ("near-limit + cache", &near_limit_with_cache),
            ("unknown window", &unknown_window),
        ]
        .into_iter()
        .map(|(label, snap)| {
            format!(
                "=== {label} ===\n{}",
                format_context_breakdown_markdown(snap)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

        insta::assert_snapshot!(matrix);
    }

    #[test]
    fn context_breakdown_uses_effective_threshold_pct_when_capped_below_configured_pct() {
        let capped = SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: Some(TEST_PROVIDER.to_owned()),
            context_window: Some(1_000_000),
            latest_context_tokens: 150_000,
            auto_compact_threshold_pct: Some(80),
            compaction_threshold_tokens: Some(400_000),
            ..SessionContextSnapshot::default()
        };

        let out = format_context_breakdown_markdown(&capped);
        assert!(
            out.contains("**Auto-compact**: 400.0K (40%, 250.0K headroom)"),
            "expected effective 40% threshold line, got:\n{out}"
        );
    }
}
