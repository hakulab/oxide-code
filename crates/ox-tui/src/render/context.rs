//! Markdown formatting for the built-in `/context` token breakdown overlay.

pub(crate) use ox_core::context::format_context_breakdown_markdown;

#[cfg(test)]
mod tests {
    use ox_core::plugin::SessionContextSnapshot;
    use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};

    use super::format_context_breakdown_markdown;
    use crate::render::markdown::{MarkdownOptions, render_markdown};
    use crate::style::theme::Theme;
    use crate::test_support::line_text;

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
            let markdown = format_context_breakdown_markdown(snap);
            format!("=== {label} ===\n{markdown}")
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

    #[test]
    fn rendered_context_breakdown_places_total_used_inside_table_and_free_space_below_border() {
        let snapshot = SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: Some(TEST_PROVIDER.to_owned()),
            context_window: Some(100_000),
            latest_context_tokens: 40_000,
            auto_compact_threshold_pct: Some(80),
            compaction_threshold_tokens: Some(80_000),
            instructions_tokens: 4_000,
            skills_tokens: 1_000,
            tool_schema_tokens: 5_000,
            user_tokens: 6_000,
            assistant_tokens: 9_000,
            attachment_tokens: 3_000,
            ..SessionContextSnapshot::default()
        };
        let theme = Theme::default();
        let opts = MarkdownOptions::new(&theme).width(Some(80));

        let markdown = format_context_breakdown_markdown(&snapshot);
        let lines: Vec<String> = render_markdown(&markdown, &opts)
            .iter()
            .map(line_text)
            .collect();

        let rendered = lines.join("\n");
        let top_border_idx = lines
            .iter()
            .position(|line| line.starts_with('┌') && line.ends_with('┐'))
            .expect("table top border should render");
        let bottom_border_idx = lines
            .iter()
            .position(|line| line.starts_with('└') && line.ends_with('┘'))
            .expect("table bottom border should render");
        let total_used_idx = lines
            .iter()
            .position(|line| line.contains("Total used"))
            .expect("Total used row should render");
        let free_space_idx = lines
            .iter()
            .position(|line| line.contains("Free space:"))
            .expect("Free space summary should render");
        let total_used_line = &lines[total_used_idx];
        let separator_line = lines.get(bottom_border_idx + 1).map(String::as_str);
        let free_space_line = &lines[free_space_idx];

        assert!(
            top_border_idx < total_used_idx,
            "expected Total used below table top border ({top_border_idx}), got {total_used_idx}:\n{rendered}"
        );
        assert_eq!(
            total_used_idx + 1,
            bottom_border_idx,
            "expected Total used immediately above table bottom border ({bottom_border_idx}), got {total_used_idx}:\n{rendered}"
        );
        assert!(
            total_used_line.starts_with('│') && total_used_line.ends_with('│'),
            "expected Total used row enclosed by table borders, got: {total_used_line:?}"
        );
        assert_eq!(
            free_space_idx,
            bottom_border_idx + 2,
            "expected Free space two lines below table bottom border ({bottom_border_idx}), got {free_space_idx}:\n{rendered}"
        );
        assert_eq!(
            separator_line,
            Some(""),
            "expected blank separator line after table bottom border, got: {separator_line:?}"
        );
        assert!(
            !free_space_line.contains('│'),
            "expected Free space outside table borders, got: {free_space_line:?}"
        );
    }
}
