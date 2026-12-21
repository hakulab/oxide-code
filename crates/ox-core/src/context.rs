//! Shared session context snapshot assembly and Markdown breakdown formatting for `/context`.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

pub use ox_protocol::plugin::SessionContextSnapshot;

use crate::agent::Agent;
use crate::client::Usage;
use crate::compaction::{
    ATTACHMENT_TOKEN_ESTIMATE, estimate_message_tokens, estimate_text_tokens,
    estimate_tool_spec_tokens, extract_prior_summary,
};
use crate::message::{ContentBlock, Message, Role};
use crate::prompt::PromptTokenBreakdown;
use crate::session::is_user_turn;
use crate::tools::LOAD_TOOL_SCHEMAS_NAME;

/// Pre-turn static context metadata derived from an [`Agent`]'s prompt, tools, and compaction
/// configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentContextMetadata {
    pub prompt_breakdown: PromptTokenBreakdown,
    pub tool_schema_tokens: u64,
    pub tool_count: u64,
    pub auto_compact_threshold_pct: Option<u8>,
    pub compaction_threshold_tokens: Option<u64>,
}

/// Computes static context-window metadata for `agent`.
#[must_use]
pub fn compute_agent_context_metadata(agent: &Agent) -> AgentContextMetadata {
    let config = agent.config();
    let prompt_breakdown = if config.system.is_none() {
        PromptTokenBreakdown::default()
    } else if let Some(breakdown) = config.system_breakdown {
        breakdown
    } else {
        let tokens = config.system.as_deref().map_or(0, estimate_text_tokens);
        PromptTokenBreakdown {
            instructions_tokens: tokens,
            skills_tokens: 0,
            mcp_index_tokens: 0,
            total_tokens: tokens,
        }
    };

    let specs = agent.tools().specs();
    let tool_count = u64::try_from(specs.len()).unwrap_or(u64::MAX);
    let tool_schema_tokens: u64 = specs
        .iter()
        .filter(|spec| !spec.deferred)
        .map(estimate_tool_spec_tokens)
        .sum();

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
        auto_compact_threshold_pct: meta.auto_compact_threshold_pct,
        compaction_threshold_tokens: meta.compaction_threshold_tokens,
        system_tokens: meta.prompt_breakdown.total_tokens,
        instructions_tokens: meta.prompt_breakdown.instructions_tokens,
        skills_tokens: meta.prompt_breakdown.skills_tokens,
        mcp_index_tokens: meta.prompt_breakdown.mcp_index_tokens,
        tool_schema_tokens: meta.tool_schema_tokens,
        tool_count: meta.tool_count,
        session_input_tokens: cumulative_usage.input_tokens,
        session_cache_read_tokens: cumulative_usage.cache_read_tokens,
        session_cache_write_tokens: cumulative_usage.cache_write_tokens,
        ..SessionContextSnapshot::default()
    };
    let has_compaction_summary = extract_prior_summary(messages).is_some();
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
    let mut loaded_deferred: BTreeSet<&str> = BTreeSet::new();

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
                    if name == LOAD_TOOL_SCHEMAS_NAME
                        && let Some(names) = arguments.get("names").and_then(|v| v.as_array())
                    {
                        for item in names.iter().filter_map(|v| v.as_str()) {
                            loaded_deferred.insert(item);
                        }
                    }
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

    snapshot.deferred_tools_loaded = u64::try_from(loaded_deferred.len()).unwrap_or(u64::MAX);
}

/// Returns the effective context-window usage in tokens for `snapshot`, preferring
/// [`SessionContextSnapshot::latest_context_tokens`] when reported and falling back to the summed
/// prompt, tool-schema, compaction-summary, and conversation estimates.
#[must_use]
pub fn effective_context_tokens(snapshot: &SessionContextSnapshot) -> u64 {
    ContextBreakdown::from_snapshot(snapshot).used
}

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
            let pct = ratio_pct(tokens, self.share_denom);
            format!("{pct:.1}%")
        }
    }
}

/// Formats `snapshot` as a Markdown context-window breakdown shared by `/context` in TUI and ACP.
#[must_use]
pub fn format_context_breakdown_markdown(snapshot: &SessionContextSnapshot) -> String {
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
