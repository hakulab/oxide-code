//! Shared session context snapshot assembly and Markdown breakdown formatting for `/context`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;

use ox_protocol::plugin::{ContextUsageDelta, ReconciledSessionContext};
use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::client::Usage;
use crate::compaction::{
    ATTACHMENT_TOKEN_ESTIMATE, estimate_message_tokens, estimate_text_tokens,
    estimate_tool_spec_tokens, has_leading_compaction_summary,
};
use crate::message::{ContentBlock, Message, Role};
use crate::prompt::PromptTokenBreakdown;
use crate::session::is_user_turn;

pub use ox_protocol::plugin::SessionContextSnapshot;

/// Pre-turn static context metadata derived from an [`Agent`]'s prompt, tools, and compaction
/// configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentContextMetadata {
    pub prompt_breakdown: PromptTokenBreakdown,
    pub tool_schema_tokens: u64,
    pub tool_count: u64,
    pub deferred_tools_loaded: u64,
    pub auto_compact_threshold_pct: Option<u8>,
    pub compaction_threshold_tokens: Option<u64>,
}

impl From<AgentContextMetadata> for SessionContextSnapshot {
    fn from(meta: AgentContextMetadata) -> Self {
        Self {
            auto_compact_threshold_pct: meta.auto_compact_threshold_pct,
            compaction_threshold_tokens: meta.compaction_threshold_tokens,
            system_tokens: meta.prompt_breakdown.total_tokens,
            instructions_tokens: meta.prompt_breakdown.instructions_tokens,
            skills_tokens: meta.prompt_breakdown.skills_tokens,
            mcp_index_tokens: meta.prompt_breakdown.mcp_index_tokens,
            tool_schema_tokens: meta.tool_schema_tokens,
            tool_count: meta.tool_count,
            deferred_tools_loaded: meta.deferred_tools_loaded,
            ..Self::default()
        }
    }
}

/// Computes static context-window metadata for `agent`.
#[must_use]
pub fn compute_agent_context_metadata(agent: &Agent) -> AgentContextMetadata {
    let config = agent.config();
    let prompt_breakdown = match (config.system.as_deref(), config.system_breakdown) {
        (None, _) => PromptTokenBreakdown::default(),
        (Some(_), Some(breakdown)) => breakdown,
        (Some(system), None) => {
            let tokens = estimate_text_tokens(system);
            PromptTokenBreakdown {
                instructions_tokens: tokens,
                skills_tokens: 0,
                mcp_index_tokens: 0,
                total_tokens: tokens,
            }
        }
    };

    let (specs, tool_count) = agent.active_tool_specs();
    let mut tool_schema_tokens = 0u64;
    let mut deferred_tools_loaded = 0;
    for spec in &specs {
        deferred_tools_loaded += u64::from(spec.deferred);
        tool_schema_tokens = tool_schema_tokens.saturating_add(estimate_tool_spec_tokens(spec));
    }

    let auto_compact_threshold_pct = config
        .compaction
        .enabled
        .then_some(config.compaction.auto_compact_pct);
    let compaction_threshold_tokens = config
        .compaction
        .enabled
        .then(|| {
            config
                .context_window
                .map(|window| config.compaction.effective_threshold(window))
        })
        .flatten();

    AgentContextMetadata {
        prompt_breakdown,
        tool_schema_tokens,
        tool_count,
        deferred_tools_loaded,
        auto_compact_threshold_pct,
        compaction_threshold_tokens,
    }
}

/// Builds a complete [`SessionContextSnapshot`] from live agent state, history, and usage.
#[must_use]
pub fn build_session_context_snapshot(
    agent: &Agent,
    messages: &[Message],
    cumulative_usage: Usage,
    latest_context_tokens: u64,
    provider: Option<String>,
    session_id: Option<String>,
) -> SessionContextSnapshot {
    let meta = compute_agent_context_metadata(agent);
    let config = agent.config();
    let mut snapshot = SessionContextSnapshot {
        model: config.model.clone(),
        provider,
        session_id,
        context_window: config.context_window,
        latest_context_tokens,
        session_input_tokens: cumulative_usage.input_tokens,
        session_cache_read_tokens: cumulative_usage.cache_read_tokens,
        session_cache_write_tokens: cumulative_usage.cache_write_tokens,
        ..meta.into()
    };
    let has_compaction_summary = has_leading_compaction_summary(messages);
    accumulate_messages_into_snapshot(messages, has_compaction_summary, &mut snapshot);
    snapshot
}

/// Accumulates per-category message token estimates and turn counts into `snapshot`.
pub fn accumulate_messages_into_snapshot(
    messages: &[Message],
    has_compaction_summary: bool,
    snapshot: &mut SessionContextSnapshot,
) {
    let mut call_names: HashMap<&str, &str> = HashMap::new();

    for (idx, message) in messages.iter().enumerate() {
        if idx == 0 && has_compaction_summary {
            snapshot.compaction_summary_tokens = estimate_message_tokens(message);
            continue;
        }
        if is_user_turn(message) {
            snapshot.user_turns = snapshot.user_turns.saturating_add(1);
        } else if message.role == Role::Assistant {
            snapshot.assistant_messages = snapshot.assistant_messages.saturating_add(1);
        }

        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    let tokens = estimate_text_tokens(text);
                    match message.role {
                        Role::User => {
                            snapshot.user_tokens = snapshot.user_tokens.saturating_add(tokens);
                        }
                        Role::Assistant => {
                            snapshot.assistant_tokens =
                                snapshot.assistant_tokens.saturating_add(tokens);
                        }
                    }
                }

                ContentBlock::Reasoning { text, .. } => {
                    snapshot.reasoning_tokens = snapshot
                        .reasoning_tokens
                        .saturating_add(estimate_text_tokens(text));
                }

                ContentBlock::RedactedReasoning { data } => {
                    snapshot.reasoning_tokens = snapshot
                        .reasoning_tokens
                        .saturating_add(estimate_text_tokens(data));
                }

                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    call_names.insert(id.as_str(), name.as_str());
                    let tokens = estimate_text_tokens(name)
                        .saturating_add(estimate_text_tokens(&arguments.to_string()));
                    snapshot.assistant_tokens = snapshot.assistant_tokens.saturating_add(tokens);
                }

                ContentBlock::ToolResult {
                    call_id, content, ..
                } => {
                    let tokens = estimate_text_tokens(content);
                    snapshot.tool_output_tokens =
                        snapshot.tool_output_tokens.saturating_add(tokens);
                    snapshot.tool_result_count = snapshot.tool_result_count.saturating_add(1);
                    let tool_name = call_names
                        .get(call_id.as_str())
                        .copied()
                        .unwrap_or("unknown");
                    if snapshot
                        .largest_tool_output
                        .as_ref()
                        .is_none_or(|(_, max_tokens)| tokens > *max_tokens)
                    {
                        snapshot.largest_tool_output = Some((tool_name.to_owned(), tokens));
                    }
                }

                ContentBlock::Attachment { .. } => {
                    snapshot.attachment_tokens = snapshot
                        .attachment_tokens
                        .saturating_add(ATTACHMENT_TOKEN_ESTIMATE);
                }
            }
        }
    }
}

/// Returns the effective context-window usage in tokens for `snapshot`, preferring
/// [`SessionContextSnapshot::latest_context_tokens`] when reported and falling back to the summed
/// local token estimates.
#[must_use]
pub fn effective_context_tokens(snapshot: &SessionContextSnapshot) -> u64 {
    snapshot.reconcile().used
}

/// Formats `snapshot` as a Markdown context-window breakdown shared by `/context` in TUI and ACP.
#[must_use]
pub fn format_context_breakdown_markdown(snapshot: &SessionContextSnapshot) -> String {
    let breakdown = ContextBreakdown::from_snapshot(snapshot);
    let mut out = String::new();

    write_context_header(&mut out, snapshot, &breakdown);
    write_context_table(&mut out, &breakdown);
    write_free_space_summary(&mut out, &breakdown);
    write_prompt_cache_summary(&mut out, snapshot);

    out
}

struct ContextBreakdown {
    instructions: u64,
    skills: u64,
    tools_and_mcp: u64,
    compaction_summary: u64,
    conversation: u64,
    attachments: u64,
    reconciled: ReconciledSessionContext,
}

impl ContextBreakdown {
    fn from_snapshot(snapshot: &SessionContextSnapshot) -> Self {
        let reconciled = snapshot.reconcile();
        let skills = snapshot.skills_tokens;
        let tools_and_mcp = snapshot
            .tool_schema_tokens
            .saturating_add(snapshot.mcp_index_tokens);
        let compaction_summary = snapshot.compaction_summary_tokens;
        let conversation = snapshot
            .user_tokens
            .saturating_add(snapshot.assistant_tokens)
            .saturating_add(snapshot.tool_output_tokens)
            .saturating_add(snapshot.reasoning_tokens);
        let attachments = snapshot.attachment_tokens;

        Self {
            instructions: reconciled.instructions_tokens,
            skills,
            tools_and_mcp,
            compaction_summary,
            conversation,
            attachments,
            reconciled,
        }
    }

    fn format_share(&self, tokens: u64) -> String {
        if self.reconciled.share_denom == 0 {
            "--".to_owned()
        } else {
            let pct = ratio_pct(tokens, self.reconciled.share_denom);
            format!("{pct:.1}%")
        }
    }

    fn format_signed_share(&self, delta: ContextUsageDelta) -> String {
        let pct = ratio_pct(delta.magnitude(), self.reconciled.share_denom);
        let formatted = format!("{pct:.1}");
        if formatted == "0.0" {
            "0.0%".to_owned()
        } else {
            let sign = delta.sign();
            format!("{sign}{formatted}%")
        }
    }
}

fn write_context_header(
    out: &mut String,
    snapshot: &SessionContextSnapshot,
    breakdown: &ContextBreakdown,
) {
    let model = snapshot.model_display_label();
    _ = writeln!(out, "**Model**: {model}");

    let used = breakdown.reconciled.used;
    let used_fmt = format_tokens(used);
    if let Some(window) = breakdown.reconciled.window {
        let window_fmt = format_tokens(window);
        let fill_pct = ratio_pct(used, window);
        if breakdown.reconciled.is_provider_reported {
            _ = writeln!(
                out,
                "**Context**: {used_fmt} / {window_fmt} ({fill_pct:.1}%)"
            );
        } else {
            _ = writeln!(
                out,
                "**Context**: {used_fmt} / {window_fmt} ({fill_pct:.1}%, estimated)"
            );
        }
    } else if breakdown.reconciled.is_provider_reported {
        _ = writeln!(out, "**Context**: {used_fmt} tokens (window unknown)");
    } else {
        _ = writeln!(
            out,
            "**Context**: {used_fmt} tokens (estimated, window unknown)"
        );
    }

    let effective_pct = match (
        snapshot.compaction_threshold_tokens,
        breakdown.reconciled.window,
    ) {
        (Some(threshold), Some(window)) => {
            Some(ratio_pct(threshold, window).clamp(0.0, 100.0).round())
        }
        _ => snapshot.auto_compact_threshold_pct.map(f64::from),
    };

    match (snapshot.compaction_threshold_tokens, effective_pct) {
        (Some(threshold), pct) => {
            let threshold_fmt = format_tokens(threshold);
            let status = match used.cmp(&threshold) {
                Ordering::Less => {
                    let headroom_fmt = format_tokens(threshold - used);
                    format!("{headroom_fmt} headroom")
                }
                Ordering::Equal => "at threshold".to_owned(),
                Ordering::Greater => {
                    let over_fmt = format_tokens(used - threshold);
                    format!("{over_fmt} over threshold")
                }
            };
            if let Some(pct) = pct {
                _ = writeln!(
                    out,
                    "**Auto-compact**: {threshold_fmt} ({pct:.0}%, {status})"
                );
            } else {
                _ = writeln!(out, "**Auto-compact**: {threshold_fmt} ({status})");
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
    let share_header = if breakdown.reconciled.window.is_some() {
        "% of window"
    } else {
        "% of used"
    };
    out.push('\n');
    _ = writeln!(out, "| Category | Tokens | {share_header} |");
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

    if breakdown.attachments > 0 {
        let tokens_fmt = format_tokens(breakdown.attachments);
        let share_fmt = breakdown.format_share(breakdown.attachments);
        _ = writeln!(out, "| Attachments | {tokens_fmt} | {share_fmt} |");
    }

    if let Some(delta) = breakdown.reconciled.provider_delta {
        let tokens_fmt = format_signed_tokens(delta);
        let share_fmt = breakdown.format_signed_share(delta);
        _ = writeln!(
            out,
            "| Estimate reconciliation | {tokens_fmt} | {share_fmt} |"
        );
    }

    let used_fmt = format_tokens(breakdown.reconciled.used);
    let used_share = breakdown.format_share(breakdown.reconciled.used);
    _ = writeln!(
        out,
        "| **Total used** | **{used_fmt}** | **{used_share}** |"
    );
}

fn write_free_space_summary(out: &mut String, breakdown: &ContextBreakdown) {
    if let Some(free) = breakdown.reconciled.free {
        let free_fmt = format_tokens(free);
        let free_share = breakdown.format_share(free);
        if breakdown.reconciled.window_overage > 0 {
            let over_fmt = format_tokens(breakdown.reconciled.window_overage);
            _ = writeln!(
                out,
                "\n**Free space**: {free_fmt} ({free_share}, {over_fmt} over window)"
            );
        } else {
            _ = writeln!(out, "\n**Free space**: {free_fmt} ({free_share})");
        }
    } else {
        _ = writeln!(out, "\n**Free space**: -- (window unknown)");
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
        "\n**Session prompt cache**: {hit_pct:.1}% hit ({read_fmt} read, {write_fmt} write, {input_fmt} uncached)"
    );
}

fn format_signed_tokens(delta: ContextUsageDelta) -> String {
    let sign = delta.sign();
    let tokens = format_tokens(delta.magnitude());
    format!("{sign}{tokens}")
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        let scaled = u64_to_f64(tokens) / 1_000_000_000.0;
        format!("{scaled:.2}B")
    } else if tokens >= 1_000_000 {
        let scaled = u64_to_f64(tokens) / 1_000_000.0;
        format!("{scaled:.2}M")
    } else if tokens >= 1_000 {
        let scaled = u64_to_f64(tokens) / 1_000.0;
        format!("{scaled:.1}K")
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
    use std::sync::Arc;

    use futures_util::StreamExt as _;
    use indoc::{formatdoc, indoc};
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        PromptTokenBreakdown, SessionContextSnapshot, build_session_context_snapshot,
        compute_agent_context_metadata, effective_context_tokens,
        format_context_breakdown_markdown,
    };
    use crate::agent::{AgentConfig, AgentEvent, RunOptions};
    use crate::client::{Usage, Wire};
    use crate::compaction::estimate_tool_spec_tokens;
    use crate::message::Message;
    use crate::permissions::SessionMode;
    use crate::test_support::{
        AgentTestBuilder, ScriptedWire, StubTool, TEST_MODEL, TEST_PROVIDER, text_turn,
        tool_call_turn,
    };
    use crate::tools::{LOAD_TOOL_SCHEMAS_NAME, ToolRegistry};

    #[test]
    fn compute_agent_context_metadata_resolves_prompt_breakdown() {
        let dir = tempdir().expect("create tempdir");
        let explicit = PromptTokenBreakdown {
            instructions_tokens: 300,
            skills_tokens: 120,
            mcp_index_tokens: 80,
            total_tokens: 500,
        };
        let cases = [
            (
                "system with breakdown preserves explicit breakdown",
                Some("abcd1234"),
                Some(explicit),
                explicit,
            ),
            (
                "system without breakdown estimates instructions",
                Some("abcd1234"),
                None,
                PromptTokenBreakdown {
                    instructions_tokens: 2,
                    skills_tokens: 0,
                    mcp_index_tokens: 0,
                    total_tokens: 2,
                },
            ),
            (
                "missing system clears stale breakdown",
                None,
                Some(explicit),
                PromptTokenBreakdown::default(),
            ),
        ];

        for (label, system, system_breakdown, expected) in cases {
            let mut cfg = AgentConfig::new(TEST_MODEL);
            cfg.system = system.map(str::to_owned);
            cfg.system_breakdown = system_breakdown;
            let agent = AgentTestBuilder::new(dir.path()).config(cfg).build();

            let meta = compute_agent_context_metadata(&agent);

            assert_eq!(meta.prompt_breakdown, expected, "case `{label}`");
        }
    }

    #[tokio::test]
    async fn context_metadata_and_snapshot_reflect_active_deferred_tools_and_reset() {
        let dir = tempdir().expect("create tempdir");
        let eager = Arc::new(StubTool::new("read").read_only());
        let deferred = Arc::new(
            StubTool::new("GitHub__create_issue")
                .with_description("Create a GitHub issue")
                .deferred(),
        );

        let mut tools = ToolRegistry::new();
        tools.register(eager);
        tools.register(deferred);

        let wire = Arc::new(ScriptedWire::from_turns([
            tool_call_turn(
                "c1",
                LOAD_TOOL_SCHEMAS_NAME,
                json!({ "names": ["GitHub__create_issue"] }),
            ),
            text_turn("Loaded."),
            text_turn("Planning."),
        ]));

        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .tools(tools)
            .build();

        let before = compute_agent_context_metadata(&agent);
        assert_eq!(before.tool_count, 2);
        assert_eq!(before.deferred_tools_loaded, 0);

        let events: Vec<AgentEvent> = agent
            .run(
                vec![Message::user("Load deferred tool")],
                RunOptions::default(),
            )
            .collect()
            .await;
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, AgentEvent::Done { .. }))
        );

        let after = compute_agent_context_metadata(&agent);
        assert_eq!(after.deferred_tools_loaded, 1);

        let snapshot = build_session_context_snapshot(&agent, &[], Usage::default(), 0, None, None);
        assert_eq!(snapshot.deferred_tools_loaded, 1);
        assert_eq!(snapshot.tool_schema_tokens, after.tool_schema_tokens);

        agent.set_session_mode(SessionMode::Plan);
        let plan = compute_agent_context_metadata(&agent);
        assert_eq!(plan.tool_count, 1);
        assert_eq!(plan.deferred_tools_loaded, 0);
        _ = agent
            .run(vec![Message::user("Plan")], RunOptions::default())
            .collect::<Vec<_>>()
            .await;
        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 3);
        for (request, metadata) in requests.iter().zip([before, after, plan]) {
            let tokens: u64 = request.tools.iter().map(estimate_tool_spec_tokens).sum();
            assert_eq!(metadata.tool_schema_tokens, tokens);
        }
        agent.set_session_mode(SessionMode::Manual);
        assert_eq!(compute_agent_context_metadata(&agent), after);

        agent.reset_session_state();
        let reset = compute_agent_context_metadata(&agent);
        assert_eq!(reset.deferred_tools_loaded, 0);
        assert_eq!(reset.tool_schema_tokens, before.tool_schema_tokens);
    }

    #[test]
    fn known_window_reconciles_local_exact_and_signed_provider_deltas() {
        let cases = [
            (
                "local-only estimates",
                SessionContextSnapshot {
                    instructions_tokens: 2_000,
                    skills_tokens: 1_000,
                    tool_schema_tokens: 3_000,
                    mcp_index_tokens: 500,
                    compaction_summary_tokens: 1_500,
                    user_tokens: 4_000,
                    assistant_tokens: 6_000,
                    tool_output_tokens: 1_500,
                    reasoning_tokens: 500,
                    ..base_snapshot()
                },
                20_000,
                "20.0K / 100.0K (20.0%, estimated)",
                "80.0K (80.0%)",
                LOCAL_ONLY_KNOWN_WINDOW_ROWS,
            ),
            (
                "exact provider match",
                SessionContextSnapshot {
                    latest_context_tokens: 25_000,
                    instructions_tokens: 5_000,
                    tool_schema_tokens: 5_000,
                    user_tokens: 6_000,
                    assistant_tokens: 9_000,
                    ..base_snapshot()
                },
                25_000,
                "25.0K / 100.0K (25.0%)",
                "75.0K (75.0%)",
                EXACT_MATCH_KNOWN_WINDOW_ROWS,
            ),
            (
                "positive provider delta with attachments",
                SessionContextSnapshot {
                    latest_context_tokens: 40_000,
                    instructions_tokens: 4_000,
                    skills_tokens: 1_000,
                    tool_schema_tokens: 5_000,
                    user_tokens: 6_000,
                    assistant_tokens: 9_000,
                    attachment_tokens: 3_000,
                    ..base_snapshot()
                },
                40_000,
                "40.0K / 100.0K (40.0%)",
                "60.0K (60.0%)",
                POSITIVE_DELTA_KNOWN_WINDOW_ROWS,
            ),
            (
                "negative provider delta",
                SessionContextSnapshot {
                    latest_context_tokens: 30_000,
                    instructions_tokens: 5_000,
                    tool_schema_tokens: 10_000,
                    user_tokens: 12_000,
                    assistant_tokens: 13_000,
                    ..base_snapshot()
                },
                30_000,
                "30.0K / 100.0K (30.0%)",
                "70.0K (70.0%)",
                NEGATIVE_DELTA_KNOWN_WINDOW_ROWS,
            ),
        ];

        for (label, snapshot, expected_effective, context_line, free_space, rows) in cases {
            let effective = effective_context_tokens(&snapshot);
            let out = format_context_breakdown_markdown(&snapshot);
            let expected =
                expected_breakdown_markdown(context_line, "% of window", rows, free_space);

            assert_eq!(effective, expected_effective, "case `{label}`");
            assert_eq!(out, expected, "case `{label}`");
        }
    }

    const LOCAL_ONLY_KNOWN_WINDOW_ROWS: &str = indoc! {"
        | System prompt & AGENTS.md | 2.0K | 2.0% |
        | Skills | 1.0K | 1.0% |
        | Tool schemas & MCP index | 3.5K | 3.5% |
        | Compaction summary | 1.5K | 1.5% |
        | Conversation turns | 12.0K | 12.0% |
        | **Total used** | **20.0K** | **20.0%** |
    "};

    const EXACT_MATCH_KNOWN_WINDOW_ROWS: &str = indoc! {"
        | System prompt & AGENTS.md | 5.0K | 5.0% |
        | Skills | 0 | 0.0% |
        | Tool schemas & MCP index | 5.0K | 5.0% |
        | Compaction summary | 0 | 0.0% |
        | Conversation turns | 15.0K | 15.0% |
        | **Total used** | **25.0K** | **25.0%** |
    "};

    const POSITIVE_DELTA_KNOWN_WINDOW_ROWS: &str = indoc! {"
        | System prompt & AGENTS.md | 4.0K | 4.0% |
        | Skills | 1.0K | 1.0% |
        | Tool schemas & MCP index | 5.0K | 5.0% |
        | Compaction summary | 0 | 0.0% |
        | Conversation turns | 15.0K | 15.0% |
        | Attachments | 3.0K | 3.0% |
        | Estimate reconciliation | +12.0K | +12.0% |
        | **Total used** | **40.0K** | **40.0%** |
    "};

    const NEGATIVE_DELTA_KNOWN_WINDOW_ROWS: &str = indoc! {"
        | System prompt & AGENTS.md | 5.0K | 5.0% |
        | Skills | 0 | 0.0% |
        | Tool schemas & MCP index | 10.0K | 10.0% |
        | Compaction summary | 0 | 0.0% |
        | Conversation turns | 25.0K | 25.0% |
        | Estimate reconciliation | -10.0K | -10.0% |
        | **Total used** | **30.0K** | **30.0%** |
    "};

    #[test]
    fn system_tokens_fallback_applies_only_when_breakdown_components_are_zero() {
        let cases = [
            (
                "legacy fallback",
                (4_000, 0, 0, 0),
                (4_000, "4.0K / 100.0K (4.0%, estimated)", "96.0K (96.0%)"),
                indoc! {"
                    | System prompt & AGENTS.md | 4.0K | 4.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 0 | 0.0% |
                    | **Total used** | **4.0K** | **4.0%** |
                "},
            ),
            (
                "full breakdown",
                (6_000, 3_000, 2_000, 1_000),
                (6_000, "6.0K / 100.0K (6.0%, estimated)", "94.0K (94.0%)"),
                indoc! {"
                    | System prompt & AGENTS.md | 3.0K | 3.0% |
                    | Skills | 2.0K | 2.0% |
                    | Tool schemas & MCP index | 1.0K | 1.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 0 | 0.0% |
                    | **Total used** | **6.0K** | **6.0%** |
                "},
            ),
            (
                "instructions-only breakdown",
                (5_000, 3_000, 0, 0),
                (3_000, "3.0K / 100.0K (3.0%, estimated)", "97.0K (97.0%)"),
                indoc! {"
                    | System prompt & AGENTS.md | 3.0K | 3.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 0 | 0.0% |
                    | **Total used** | **3.0K** | **3.0%** |
                "},
            ),
            (
                "skills-only breakdown",
                (2_000, 0, 2_000, 0),
                (2_000, "2.0K / 100.0K (2.0%, estimated)", "98.0K (98.0%)"),
                indoc! {"
                    | System prompt & AGENTS.md | 0 | 0.0% |
                    | Skills | 2.0K | 2.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 0 | 0.0% |
                    | **Total used** | **2.0K** | **2.0%** |
                "},
            ),
            (
                "MCP-only breakdown",
                (1_000, 0, 0, 1_000),
                (1_000, "1.0K / 100.0K (1.0%, estimated)", "99.0K (99.0%)"),
                indoc! {"
                    | System prompt & AGENTS.md | 0 | 0.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 1.0K | 1.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 0 | 0.0% |
                    | **Total used** | **1.0K** | **1.0%** |
                "},
            ),
        ];

        for (
            label,
            (system_tokens, instructions_tokens, skills_tokens, mcp_index_tokens),
            (expected_effective, context_line, free_space),
            rows,
        ) in cases
        {
            let snapshot = SessionContextSnapshot {
                system_tokens,
                instructions_tokens,
                skills_tokens,
                mcp_index_tokens,
                ..base_snapshot()
            };

            let effective = effective_context_tokens(&snapshot);
            let out = format_context_breakdown_markdown(&snapshot);
            let expected =
                expected_breakdown_markdown(context_line, "% of window", rows, free_space);

            assert_eq!(effective, expected_effective, "case `{label}`");
            assert_eq!(out, expected, "case `{label}`");
        }
    }

    #[test]
    fn attachments_row_is_conditional_and_excluded_from_conversation_turns() {
        let without_attachments = SessionContextSnapshot {
            user_tokens: 6_000,
            assistant_tokens: 4_000,
            attachment_tokens: 0,
            ..base_snapshot()
        };
        let with_attachments = SessionContextSnapshot {
            attachment_tokens: 2_000,
            ..without_attachments.clone()
        };

        let effective_without = effective_context_tokens(&without_attachments);
        let effective_with = effective_context_tokens(&with_attachments);
        let out_without = format_context_breakdown_markdown(&without_attachments);
        let out_with = format_context_breakdown_markdown(&with_attachments);

        assert_eq!(effective_without, 10_000);
        assert_eq!(effective_with, 12_000);
        assert!(out_without.contains(indoc! {"
            | Conversation turns | 10.0K | 10.0% |
            | **Total used** | **10.0K** | **10.0%** |
        "}));
        assert!(out_with.contains(indoc! {"
            | Conversation turns | 10.0K | 10.0% |
            | Attachments | 2.0K | 2.0% |
            | **Total used** | **12.0K** | **12.0%** |
        "}));
    }

    #[test]
    fn tiny_provider_delta_omits_sign_when_share_rounds_to_zero() {
        let cases = [
            (
                "tiny positive delta",
                10_001,
                "| Estimate reconciliation | +1 | 0.0% |",
            ),
            (
                "tiny negative delta",
                9_999,
                "| Estimate reconciliation | -1 | 0.0% |",
            ),
            (
                "positive above 0.05%",
                10_051,
                "| Estimate reconciliation | +51 | +0.1% |",
            ),
            (
                "negative above 0.05%",
                9_949,
                "| Estimate reconciliation | -51 | -0.1% |",
            ),
        ];

        for (label, latest_context_tokens, expected_row) in cases {
            let snapshot = SessionContextSnapshot {
                latest_context_tokens,
                instructions_tokens: 10_000,
                ..base_snapshot()
            };

            let out = format_context_breakdown_markdown(&snapshot);

            assert!(
                out.contains(expected_row),
                "case `{label}`: expected `{expected_row}`, got:\n{out}"
            );
        }
    }

    #[test]
    fn unknown_context_window_reconciles_shares_across_delta_cases() {
        let cases = [
            (
                "local-only estimated",
                2_000,
                8_000,
                0,
                "10.0K tokens (estimated, window unknown)",
                indoc! {"
                    | System prompt & AGENTS.md | 2.0K | 20.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 8.0K | 80.0% |
                    | **Total used** | **10.0K** | **100.0%** |
                "},
            ),
            (
                "exact match",
                2_000,
                8_000,
                10_000,
                "10.0K tokens (window unknown)",
                indoc! {"
                    | System prompt & AGENTS.md | 2.0K | 20.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 8.0K | 80.0% |
                    | **Total used** | **10.0K** | **100.0%** |
                "},
            ),
            (
                "positive delta",
                2_000,
                6_000,
                10_000,
                "10.0K tokens (window unknown)",
                indoc! {"
                    | System prompt & AGENTS.md | 2.0K | 20.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 6.0K | 60.0% |
                    | Estimate reconciliation | +2.0K | +20.0% |
                    | **Total used** | **10.0K** | **100.0%** |
                "},
            ),
            (
                "negative delta",
                4_000,
                8_000,
                10_000,
                "10.0K tokens (window unknown)",
                indoc! {"
                    | System prompt & AGENTS.md | 4.0K | 40.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 8.0K | 80.0% |
                    | Estimate reconciliation | -2.0K | -20.0% |
                    | **Total used** | **10.0K** | **100.0%** |
                "},
            ),
        ];

        for window in [None, Some(0)] {
            for (label, instructions_tokens, user_tokens, latest, context_line, rows) in cases {
                let snapshot = SessionContextSnapshot {
                    context_window: window,
                    latest_context_tokens: latest,
                    instructions_tokens,
                    user_tokens,
                    ..base_snapshot()
                };

                let effective = effective_context_tokens(&snapshot);
                let out = format_context_breakdown_markdown(&snapshot);
                let expected = expected_breakdown_markdown(
                    context_line,
                    "% of used",
                    rows,
                    "-- (window unknown)",
                );

                assert_eq!(effective, 10_000, "case `{label}` (window = {window:?})");
                assert_eq!(out, expected, "case `{label}` (window = {window:?})");
            }
        }
    }

    #[test]
    fn unknown_context_window_with_zero_usage_renders_placeholders() {
        let expected = expected_breakdown_markdown(
            "0 tokens (estimated, window unknown)",
            "% of used",
            indoc! {"
                | System prompt & AGENTS.md | 0 | -- |
                | Skills | 0 | -- |
                | Tool schemas & MCP index | 0 | -- |
                | Compaction summary | 0 | -- |
                | Conversation turns | 0 | -- |
                | **Total used** | **0** | **--** |
            "},
            "-- (window unknown)",
        );

        for window in [None, Some(0)] {
            let snapshot = SessionContextSnapshot {
                context_window: window,
                ..base_snapshot()
            };

            let out = format_context_breakdown_markdown(&snapshot);

            assert_eq!(out, expected, "window = {window:?}");
        }
    }

    #[test]
    fn over_window_and_zero_usage_with_known_window() {
        let cases = [
            (
                "over window",
                SessionContextSnapshot {
                    latest_context_tokens: 125_000,
                    instructions_tokens: 25_000,
                    user_tokens: 100_000,
                    ..base_snapshot()
                },
                "125.0K / 100.0K (125.0%)",
                "0 (0.0%, 25.0K over window)",
                indoc! {"
                    | System prompt & AGENTS.md | 25.0K | 25.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 100.0K | 100.0% |
                    | **Total used** | **125.0K** | **125.0%** |
                "},
            ),
            (
                "zero usage with known window",
                base_snapshot(),
                "0 / 100.0K (0.0%, estimated)",
                "100.0K (100.0%)",
                indoc! {"
                    | System prompt & AGENTS.md | 0 | 0.0% |
                    | Skills | 0 | 0.0% |
                    | Tool schemas & MCP index | 0 | 0.0% |
                    | Compaction summary | 0 | 0.0% |
                    | Conversation turns | 0 | 0.0% |
                    | **Total used** | **0** | **0.0%** |
                "},
            ),
        ];

        for (label, snapshot, context_line, free_space, rows) in cases {
            let out = format_context_breakdown_markdown(&snapshot);
            let expected =
                expected_breakdown_markdown(context_line, "% of window", rows, free_space);

            assert_eq!(out, expected, "case `{label}`");
        }
    }

    #[test]
    fn saturating_large_u64_inputs_do_not_overflow_or_panic() {
        let saturated_local = SessionContextSnapshot {
            context_window: Some(u64::MAX),
            latest_context_tokens: 0,
            instructions_tokens: u64::MAX,
            skills_tokens: u64::MAX,
            tool_schema_tokens: u64::MAX,
            mcp_index_tokens: u64::MAX,
            compaction_summary_tokens: u64::MAX,
            user_tokens: u64::MAX,
            assistant_tokens: u64::MAX,
            tool_output_tokens: u64::MAX,
            reasoning_tokens: u64::MAX,
            attachment_tokens: u64::MAX,
            session_input_tokens: u64::MAX,
            session_cache_read_tokens: u64::MAX,
            session_cache_write_tokens: u64::MAX,
            ..base_snapshot()
        };
        let extreme_positive_delta = SessionContextSnapshot {
            context_window: Some(1_000_000),
            latest_context_tokens: u64::MAX,
            instructions_tokens: 1_000,
            ..base_snapshot()
        };
        let extreme_negative_delta = SessionContextSnapshot {
            context_window: None,
            latest_context_tokens: 1_000,
            user_tokens: u64::MAX,
            ..base_snapshot()
        };

        let local_out = format_context_breakdown_markdown(&saturated_local);
        let pos_out = format_context_breakdown_markdown(&extreme_positive_delta);
        let neg_out = format_context_breakdown_markdown(&extreme_negative_delta);

        assert_eq!(effective_context_tokens(&saturated_local), u64::MAX);
        assert!(local_out.contains("| **Total used** | **18446744073.71B** | **100.0%** |"));
        assert!(local_out.contains("**Free space**: 0 (0.0%)"));
        assert!(local_out.contains("**Session prompt cache**: 100.0% hit ("));

        assert_eq!(effective_context_tokens(&extreme_positive_delta), u64::MAX);
        assert!(pos_out.contains("| Estimate reconciliation | +18446744073.71B |"));
        assert!(pos_out.contains("**Free space**: 0 (0.0%, 18446744073.71B over window)"));

        assert_eq!(effective_context_tokens(&extreme_negative_delta), 1_000);
        assert!(neg_out.contains("| Estimate reconciliation | -18446744073.71B |"));
        assert!(neg_out.contains("**Free space**: -- (window unknown)"));
    }

    #[test]
    fn auto_compact_header_formats_threshold_percentage_and_boundary_states() {
        let cases = [
            (
                "known window with headroom",
                (Some(100_000), 60_000, Some(85), Some(80_000)),
                "**Auto-compact**: 80.0K (80%, 20.0K headroom)",
            ),
            (
                "exact used equals threshold",
                (Some(100_000), 80_000, Some(80), Some(80_000)),
                "**Auto-compact**: 80.0K (80%, at threshold)",
            ),
            (
                "above threshold",
                (Some(100_000), 90_000, Some(80), Some(80_000)),
                "**Auto-compact**: 80.0K (80%, 10.0K over threshold)",
            ),
            (
                "threshold above window clamps percentage to 100%",
                (Some(100_000), 60_000, Some(80), Some(120_000)),
                "**Auto-compact**: 120.0K (100%, 60.0K headroom)",
            ),
            (
                "threshold with percentage and unknown window",
                (None, 60_000, Some(80), Some(80_000)),
                "**Auto-compact**: 80.0K (80%, 20.0K headroom)",
            ),
            (
                "zero window falls back to configured percentage",
                (Some(0), 60_000, Some(80), Some(80_000)),
                "**Auto-compact**: 80.0K (80%, 20.0K headroom)",
            ),
            (
                "threshold without percentage with headroom",
                (None, 50_000, None, Some(80_000)),
                "**Auto-compact**: 80.0K (30.0K headroom)",
            ),
            (
                "threshold without percentage at threshold",
                (None, 80_000, None, Some(80_000)),
                "**Auto-compact**: 80.0K (at threshold)",
            ),
            (
                "percentage-only without token threshold",
                (None, 60_000, Some(80), None),
                "**Auto-compact**: 80% of context window",
            ),
            (
                "disabled",
                (Some(100_000), 20_000, None, None),
                "**Auto-compact**: disabled",
            ),
        ];

        for (
            label,
            (
                context_window,
                latest_context_tokens,
                auto_compact_threshold_pct,
                compaction_threshold_tokens,
            ),
            expected_line,
        ) in cases
        {
            let snapshot = SessionContextSnapshot {
                context_window,
                latest_context_tokens,
                auto_compact_threshold_pct,
                compaction_threshold_tokens,
                ..base_snapshot()
            };

            let out = format_context_breakdown_markdown(&snapshot);
            let actual_line = out
                .lines()
                .find(|line| line.starts_with("**Auto-compact**:"))
                .expect("auto-compact header line");

            assert_eq!(actual_line, expected_line, "case `{label}`");
        }
    }

    #[test]
    fn header_uses_model_display_name_without_provider_and_formats_prompt_cache_hit_ratio() {
        let snapshot = SessionContextSnapshot {
            model_display_name: Some("  Synthetic Model Pro  ".to_owned()),
            provider: Some(TEST_PROVIDER.to_owned()),
            session_input_tokens: 2_000,
            session_cache_read_tokens: 6_000,
            session_cache_write_tokens: 2_000,
            ..base_snapshot()
        };

        let out = format_context_breakdown_markdown(&snapshot);

        assert!(out.starts_with("**Model**: Synthetic Model Pro\n"));
        assert!(!out.contains(TEST_PROVIDER));
        assert!(out.contains(
            "**Session prompt cache**: 60.0% hit (6.0K read, 2.0K write, 2.0K uncached)\n"
        ));

        let blank_display = SessionContextSnapshot {
            model_display_name: Some("   ".to_owned()),
            ..base_snapshot()
        };
        let fallback_out = format_context_breakdown_markdown(&blank_display);
        assert!(fallback_out.starts_with(&format!("**Model**: {TEST_MODEL}\n")));
        assert!(!fallback_out.contains(TEST_PROVIDER));
    }

    fn base_snapshot() -> SessionContextSnapshot {
        SessionContextSnapshot {
            model: TEST_MODEL.to_owned(),
            provider: Some(TEST_PROVIDER.to_owned()),
            context_window: Some(100_000),
            ..SessionContextSnapshot::default()
        }
    }

    fn expected_breakdown_markdown(
        context_line: &str,
        share_header: &str,
        rows: &str,
        free_space: &str,
    ) -> String {
        let rows = rows.trim_end_matches('\n');
        formatdoc! {"
            **Model**: {TEST_MODEL}
            **Context**: {context_line}
            **Auto-compact**: disabled

            | Category | Tokens | {share_header} |
            | --- | ---: | ---: |
            {rows}

            **Free space**: {free_space}
        "}
    }
}
