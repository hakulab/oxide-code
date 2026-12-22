//! Conversation history compaction boundaries, skill preservation, and plugin dispatch.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::path::Path;

use indoc::formatdoc;
use serde_json::Value;
use thiserror::Error;

use crate::budget::{allocate_fair_budgets, truncate_chars_with_marker};
use crate::config::CompactionConfig;
use crate::escape_xml_attr;
use crate::message::{ContentBlock, Message, Role, ToolSpec};
use crate::plugin::{CompactionRpcParams, PluginError, PluginManager};
use crate::session::{SessionError, is_user_turn};
use crate::skills::{LOAD_SKILL_TOOL_NAME, SkillActivation, SkillRegistry, format_skill_block};
use crate::subagent::INVOKE_SUBAGENT_TOOL_NAME;
use crate::tools::ToolRegistry;

/// Opening sentinel tag wrapping a persisted compaction summary message.
pub const SUMMARY_OPEN_TAG: &str = "<compaction-summary>";

/// Closing sentinel tag wrapping a persisted compaction summary message.
pub const SUMMARY_CLOSE_TAG: &str = "</compaction-summary>";

/// Maximum total characters of active on-demand skill bodies preserved across compaction.
pub const MAX_PRESERVED_SKILLS_CHARS: usize = 16_000;

/// Maximum number of recent subagent outputs preserved across compaction.
pub const MAX_PRESERVED_SUBAGENT_OUTPUTS: usize = 3;

/// Maximum total characters of subagent outputs preserved across compaction.
pub const MAX_PRESERVED_SUBAGENT_CHARS: usize = 8_000;

/// Maximum total characters of active deferred tool schemas preserved across compaction.
pub const MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS: usize = 8_000;

const ACTIVE_SKILLS_OPEN_TAG: &str = "<active-skills>";
const ACTIVE_SKILLS_CLOSE_TAG: &str = "</active-skills>";
const SUBAGENT_OUTPUTS_OPEN_TAG: &str = "<subagent-outputs>";
const SUBAGENT_OUTPUTS_CLOSE_TAG: &str = "</subagent-outputs>";
const ARCHIVED_TRANSCRIPT_PREFIX: &str = "<archived-transcript";

const MIN_PRESERVED_SKILL_CHARS: usize = 64;
const MIN_PRESERVED_SUBAGENT_CHARS: usize = 64;
const MAX_SUBAGENT_TASK_ATTR_CHARS: usize = 160;
const TRUNCATION_MARKER: &str = "\n[truncated]";

pub(crate) const ATTACHMENT_TOKEN_ESTIMATE: u64 = 256;

/// Reason a compaction run was initiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    /// Explicitly requested by the user.
    Manual,
    /// Triggered automatically when context fill reached the configured threshold.
    Auto,
}

impl CompactionTrigger {
    /// Returns the lowercase wire / persistence name for this trigger.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

/// Errors produced while compacting a conversation.
#[derive(Debug, Error)]
pub enum CompactionError {
    /// The conversation did not have a valid cut point to compact.
    #[error("conversation has too few messages to compact")]
    NothingToCompact,
    /// No plugin capable of handling `compaction/compact` is active.
    #[error("no compaction plugin available (install or enable ox-plugin-compaction)")]
    Unavailable,
    /// The summarizer produced an empty or whitespace-only summary.
    #[error("compaction summarizer returned an empty summary")]
    EmptySummary,
    /// Underlying compaction plugin RPC or transport error.
    #[error(transparent)]
    Plugin(#[from] PluginError),
    /// Session persistence error while recording the compaction boundary.
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Formats a user-facing message for [`CompactionError::NothingToCompact`], mentioning the
/// configured `keep_recent_tokens` retention window when non-zero.
#[must_use]
pub fn format_nothing_to_compact(keep_recent_tokens: u64) -> String {
    if keep_recent_tokens == 0 {
        "Nothing to compact yet.".to_owned()
    } else {
        format!(
            "Nothing to compact yet (conversation is within the {keep_recent_tokens}-token retention window)."
        )
    }
}

/// Result of a successful compaction run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    /// Number of messages before compaction.
    pub before_messages: usize,
    /// Number of messages after compaction (including the summary message).
    pub after_messages: usize,
    /// Final wrapped compaction summary inserted at the start of the active history.
    pub summary: String,
    /// Trigger that initiated compaction.
    pub trigger: CompactionTrigger,
    /// Number of leading messages replaced by the summary.
    pub compacted_prefix_len: usize,
}

/// Parsed representation of a `<compaction-summary>` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionSummaryView {
    /// Inner summary body with any `<archived-transcript ... />` pointer stripped.
    pub summary: String,
    /// Session identifier referenced by an `<archived-transcript>` pointer, if present.
    pub archived_session_id: Option<String>,
    /// Inclusive `(start_seq, end_seq)` sequence range referenced by an `<archived-transcript>`
    /// pointer, if present.
    pub archived_seq_range: Option<(i64, i64)>,
}

/// Estimates the approximate token count of `text`.
///
/// Counts CJK, Hangul, Kana, and fullwidth characters at ~1 token per character and all other
/// characters at ~4 characters per token.
pub fn estimate_text_tokens(text: &str) -> u64 {
    let (cjk, other) = count_token_chars(text);
    cjk.saturating_add(other / 4)
}

/// Estimates the approximate token count of a [`ToolSpec`] across its name, description, and JSON
/// input schema.
pub fn estimate_tool_spec_tokens(spec: &ToolSpec) -> u64 {
    let mut cjk: u64 = 0;
    let mut other: u64 = 0;

    for part in [
        spec.name.as_str(),
        spec.description.as_str(),
        &spec.input_schema.to_string(),
    ] {
        let (part_cjk, part_other) = count_token_chars(part);
        cjk = cjk.saturating_add(part_cjk);
        other = other.saturating_add(part_other);
    }

    cjk.saturating_add(other / 4)
}

/// Estimates the approximate token count of `message` using CJK-aware character heuristics plus a
/// fixed allowance per attachment.
pub fn estimate_message_tokens(message: &Message) -> u64 {
    let mut cjk: u64 = 0;
    let mut other: u64 = 0;
    let mut attachment_tokens: u64 = 0;

    let mut add_text = |text: &str| {
        let (text_cjk, text_other) = count_token_chars(text);
        cjk = cjk.saturating_add(text_cjk);
        other = other.saturating_add(text_other);
    };

    for block in &message.content {
        match block {
            ContentBlock::Text { text } | ContentBlock::Reasoning { text, .. } => {
                add_text(text);
            }

            ContentBlock::RedactedReasoning { data } => {
                add_text(data);
            }

            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                add_text(name);
                add_text(&arguments.to_string());
            }

            ContentBlock::ToolResult { content, .. } => {
                add_text(content);
            }

            ContentBlock::Attachment { .. } => {
                attachment_tokens = attachment_tokens.saturating_add(ATTACHMENT_TOKEN_ESTIMATE);
            }
        }
    }

    cjk.saturating_add(other / 4)
        .saturating_add(attachment_tokens)
}

fn count_token_chars(text: &str) -> (u64, u64) {
    let mut cjk: u64 = 0;
    let mut other: u64 = 0;

    for ch in text.chars() {
        if is_cjk_or_fullwidth(ch) {
            cjk = cjk.saturating_add(1);
        } else {
            other = other.saturating_add(1);
        }
    }

    (cjk, other)
}

const fn is_cjk_or_fullwidth(c: char) -> bool {
    if c.is_ascii() {
        return false;
    }

    matches!(
        c as u32,
        0x1100..=0x11FF
            | 0x2E80..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7FF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
            | 0x30000..=0x323AF
    )
}

/// Finds the message index where compaction should split `messages` into
/// `(to_summarize = &messages[..cut], to_keep = &messages[cut..])`.
///
/// Always snaps strictly to a human user turn (`is_user_turn(&messages[i])`) with `i > 0` so
/// `ToolCall` / `ToolResult` pairs are never split across the compaction boundary. Returns `None`
/// when no valid cut point exists or the entire conversation fits within `keep_recent_tokens`.
pub fn find_cut_point(messages: &[Message], keep_recent_tokens: u64) -> Option<usize> {
    if messages.len() < 2 {
        return None;
    }

    let mut kept_tokens: u64 = 0;
    for i in (1..messages.len()).rev() {
        kept_tokens = kept_tokens.saturating_add(estimate_message_tokens(&messages[i]));
        if is_user_turn(&messages[i]) && kept_tokens >= keep_recent_tokens {
            return Some(i);
        }
    }

    None
}

/// Extracts the inner summary text when `messages[0]` is a prior `<compaction-summary>` message.
pub fn extract_prior_summary(messages: &[Message]) -> Option<&str> {
    let first = messages.first()?;
    if first.role != Role::User || first.content.len() != 1 {
        return None;
    }
    let ContentBlock::Text { text } = &first.content[0] else {
        return None;
    };
    extract_summary_envelope(text)
}

/// Parses a `<compaction-summary>` message into its summary body and optional archival pointer.
///
/// Returns `None` when `text` is not a `<compaction-summary>...</compaction-summary>` envelope.
pub fn parse_compaction_summary(text: &str) -> Option<CompactionSummaryView> {
    let inner = extract_summary_envelope(text)?;
    let Some(pointer) = extract_archived_transcript_pointer(inner) else {
        return Some(CompactionSummaryView {
            summary: inner.to_owned(),
            archived_session_id: None,
            archived_seq_range: None,
        });
    };

    let summary = inner[..pointer.start].trim_end().to_owned();

    Some(CompactionSummaryView {
        summary,
        archived_session_id: pointer.session_id,
        archived_seq_range: pointer.seq_range,
    })
}

/// Collects on-demand skill names active in `prefix` or `prior_summary`, loads their bodies from
/// `skills` (skipping [`SkillActivation::Always`] skills), and formats an `<active-skills>` block
/// bounded by [`MAX_PRESERVED_SKILLS_CHARS`].
pub fn extract_active_skills_block(
    prefix: &[Message],
    prior_summary: Option<&str>,
    skills: &SkillRegistry,
) -> Option<String> {
    extract_active_skills_block_excluding(prefix, prior_summary, skills, &[])
}

pub(crate) fn extract_active_skills_block_excluding(
    prefix: &[Message],
    prior_summary: Option<&str>,
    skills: &SkillRegistry,
    pinned_skills: &[String],
) -> Option<String> {
    let mut names = collect_active_skill_names(prefix, prior_summary);
    for pinned in pinned_skills {
        names.remove(pinned.trim());
    }
    format_active_skills_block_with_budget(&names, skills, MAX_PRESERVED_SKILLS_CHARS)
}

/// Collects skill names already injected into the active post-compaction history.
///
/// Skips a leading `<compaction-summary>` message so skills listed in `<active-skills>` can be
/// re-injected after compaction.
pub(crate) fn collect_loaded_skill_names(messages: &[Message]) -> BTreeSet<String> {
    let active_messages = if extract_prior_summary(messages).is_some() {
        &messages[1..]
    } else {
        messages
    };
    collect_active_skill_names(active_messages, None)
}

fn collect_active_skill_names(prefix: &[Message], prior_summary: Option<&str>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();

    if let Some(prior) = prior_summary
        && let Some(section) =
            extract_tag_inner(prior, ACTIVE_SKILLS_OPEN_TAG, ACTIVE_SKILLS_CLOSE_TAG)
    {
        collect_skill_tag_names(section, &mut names);
    }

    let mut pending_load_skills: HashMap<&str, String> = HashMap::new();

    for msg in prefix {
        if msg.role == Role::Assistant
            && msg
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
        {
            pending_load_skills.clear();
        }
        for block in &msg.content {
            match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } if name == LOAD_SKILL_TOOL_NAME => {
                    if let Some(skill_name) = arguments
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        pending_load_skills.insert(id.as_str(), skill_name.to_owned());
                    }
                }

                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let pending_skill = pending_load_skills.remove(call_id.as_str());
                    if *is_error {
                        continue;
                    }
                    if let Some(skill_name) = pending_skill
                        && !content.starts_with(r#"<skill name=""#)
                    {
                        names.insert(skill_name);
                    }
                    collect_skill_tag_names(content, &mut names);
                }

                ContentBlock::Text { text } if msg.role == Role::User => {
                    collect_skill_tag_names(text, &mut names);
                }

                _ => {}
            }
        }
    }

    names
}

fn format_active_skills_block_with_budget(
    names: &BTreeSet<String>,
    skills: &SkillRegistry,
    max_chars: usize,
) -> Option<String> {
    let mut loaded = Vec::new();
    for name in names {
        let Some(skill) = skills.get(name) else {
            continue;
        };
        if skill.activation == SkillActivation::Always {
            continue;
        }
        let Ok(body) = skills.load_body(name) else {
            continue;
        };
        loaded.push((name.as_str(), body));
    }

    if loaded.is_empty() {
        return None;
    }

    let wrapper_overhead: usize = loaded
        .iter()
        .map(|(name, _)| format_skill_block(name, "").chars().count() + 1)
        .sum();
    let body_budget = max_chars.saturating_sub(wrapper_overhead);
    let body_lengths: Vec<usize> = loaded
        .iter()
        .map(|(_, body)| body.chars().count())
        .collect();
    let allocations = allocate_fair_budgets(&body_lengths, body_budget);

    let mut entries = String::new();
    for (((name, body), body_len), alloc) in loaded.into_iter().zip(body_lengths).zip(allocations) {
        if !entries.is_empty() {
            entries.push('\n');
        }

        if body_len <= alloc {
            let entry = format_skill_block(name, &body);
            entries.push_str(&entry);
        } else if alloc < MIN_PRESERVED_SKILL_CHARS {
            let pointer = format!(r#"<!-- omitted over budget: call load_skill("{name}") -->"#);
            entries.push_str(&pointer);
        } else {
            let truncated = truncate_chars_with_marker(&body, alloc, TRUNCATION_MARKER);
            let entry = format_skill_block(name, &truncated);
            entries.push_str(&entry);
        }
    }

    Some(formatdoc! {"
        {ACTIVE_SKILLS_OPEN_TAG}
        {entries}
        {ACTIVE_SKILLS_CLOSE_TAG}"
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubagentOutputEntry {
    profile: Option<String>,
    task: String,
    output: String,
}

/// Collects recent non-error subagent outputs from `prior_summary` and `prefix`, retaining at most
/// [`MAX_PRESERVED_SUBAGENT_OUTPUTS`] entries budgeted fairly within
/// [`MAX_PRESERVED_SUBAGENT_CHARS`], and formats a `<subagent-outputs>` block.
pub fn extract_subagent_outputs_block(
    prefix: &[Message],
    prior_summary: Option<&str>,
) -> Option<String> {
    let mut entries = Vec::new();
    if let Some(prior) = prior_summary {
        collect_prior_subagent_outputs(prior, &mut entries);
    }
    collect_prefix_subagent_outputs(prefix, &mut entries);

    if entries.len() > MAX_PRESERVED_SUBAGENT_OUTPUTS {
        let drop_count = entries.len() - MAX_PRESERVED_SUBAGENT_OUTPUTS;
        entries.drain(..drop_count);
    }

    format_subagent_outputs_block_with_budget(&entries, MAX_PRESERVED_SUBAGENT_CHARS)
}

fn collect_prior_subagent_outputs(prior_summary: &str, out: &mut Vec<SubagentOutputEntry>) {
    let Some(section) = extract_tag_inner(
        prior_summary,
        SUBAGENT_OUTPUTS_OPEN_TAG,
        SUBAGENT_OUTPUTS_CLOSE_TAG,
    ) else {
        return;
    };

    let mut rest = section;
    while let Some(open_start) = rest.find("<subagent") {
        let after_open = &rest[open_start..];
        let Some(open_end) = after_open.find('>') else {
            break;
        };
        let open_tag = &after_open[..=open_end];
        let after_tag = &after_open[open_end + 1..];
        let Some(close_pos) = after_tag.find("</subagent>") else {
            break;
        };
        let body = after_tag[..close_pos].trim();
        if !body.is_empty() {
            out.push(SubagentOutputEntry {
                profile: extract_xml_attr(open_tag, "profile"),
                task: extract_xml_attr(open_tag, "task").unwrap_or_default(),
                output: body.to_owned(),
            });
        }
        rest = &after_tag[close_pos + "</subagent>".len()..];
    }
}

fn collect_prefix_subagent_outputs(prefix: &[Message], out: &mut Vec<SubagentOutputEntry>) {
    let mut pending: HashMap<&str, (Option<String>, String)> = HashMap::new();

    for msg in prefix {
        if msg.role == Role::Assistant
            && msg
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
        {
            pending.clear();
        }
        for block in &msg.content {
            match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } if name == INVOKE_SUBAGENT_TOOL_NAME => {
                    let profile = arguments
                        .get("profile")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let task = arguments
                        .get("prompt")
                        .and_then(Value::as_str)
                        .map(normalize_subagent_task)
                        .unwrap_or_default();
                    pending.insert(id.as_str(), (profile, task));
                }

                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let Some((profile, task)) = pending.remove(call_id.as_str()) else {
                        continue;
                    };
                    if *is_error {
                        continue;
                    }
                    let trimmed = content.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    out.push(SubagentOutputEntry {
                        profile,
                        task,
                        output: trimmed.to_owned(),
                    });
                }

                _ => {}
            }
        }
    }
}

fn normalize_subagent_task(prompt: &str) -> String {
    ox_protocol::display::sanitize_single_line_checked(prompt, MAX_SUBAGENT_TASK_ATTR_CHARS)
        .0
        .unwrap_or_default()
}

fn format_subagent_outputs_block_with_budget(
    entries: &[SubagentOutputEntry],
    max_chars: usize,
) -> Option<String> {
    if entries.is_empty() {
        return None;
    }

    let wrapper_overhead: usize = entries
        .iter()
        .map(|entry| {
            format_subagent_entry(entry.profile.as_deref(), &entry.task, "")
                .chars()
                .count()
                + 1
        })
        .sum();
    let body_budget = max_chars.saturating_sub(wrapper_overhead);
    let body_lengths: Vec<usize> = entries
        .iter()
        .map(|entry| entry.output.chars().count())
        .collect();
    let allocations = allocate_fair_budgets(&body_lengths, body_budget);

    let mut rendered = String::new();
    for ((entry, body_len), alloc) in entries.iter().zip(body_lengths).zip(allocations) {
        let body = if body_len <= alloc {
            entry.output.clone()
        } else if alloc < MIN_PRESERVED_SUBAGENT_CHARS {
            continue;
        } else {
            truncate_chars_with_marker(&entry.output, alloc, TRUNCATION_MARKER)
        };

        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(&format_subagent_entry(
            entry.profile.as_deref(),
            &entry.task,
            &body,
        ));
    }

    if rendered.is_empty() {
        return None;
    }

    Some(formatdoc! {"
        {SUBAGENT_OUTPUTS_OPEN_TAG}
        {rendered}
        {SUBAGENT_OUTPUTS_CLOSE_TAG}"
    })
}

fn format_subagent_entry(profile: Option<&str>, task: &str, body: &str) -> String {
    let escaped_task = escape_xml_attr(task);
    match profile {
        Some(profile) => {
            let escaped_profile = escape_xml_attr(profile);
            formatdoc! {r#"
                <subagent profile="{escaped_profile}" task="{escaped_task}">
                {body}
                </subagent>"#
            }
        }
        None => formatdoc! {r#"
            <subagent task="{escaped_task}">
            {body}
            </subagent>"#
        },
    }
}

/// Prunes active deferred tools after compaction using greedy selection over their serialized
/// [`ToolSpec`] character lengths.
///
/// Candidates are ordered by `last_used_turn` descending (breaking ties by tool name ascending).
/// Each tool whose serialized schema fits within the remaining `max_chars` budget is preserved,
/// while evicted tools return to the compact deferred index and can be reloaded via
/// `load_tool_schemas`.
pub fn prune_deferred_tools(
    active: &BTreeMap<String, usize>,
    tools: &ToolRegistry,
    max_chars: usize,
) -> BTreeMap<String, usize> {
    let mut candidates: Vec<(&str, usize, usize)> = active
        .iter()
        .filter_map(|(name, &last_used_turn)| {
            let spec = tools.get(name)?.spec();
            if !spec.deferred {
                return None;
            }
            let len = serde_json::to_string(&spec).map_or(0, |s| s.chars().count());
            Some((name.as_str(), last_used_turn, len))
        })
        .collect();

    if candidates.is_empty() {
        return BTreeMap::new();
    }

    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut used = 0usize;
    let mut kept = BTreeMap::new();
    for (name, last_used_turn, len) in candidates {
        if let Some(next) = used.checked_add(len)
            && next <= max_chars
        {
            used = next;
            kept.insert(name.to_owned(), last_used_turn);
        }
    }
    kept
}

/// Parameters for executing a compaction pass over a conversation history.
pub(crate) struct CompactRequest<'a> {
    pub(crate) model: &'a str,
    pub(crate) cwd: &'a Path,
    pub(crate) trusted: bool,
    pub(crate) config: &'a CompactionConfig,
    pub(crate) skills: &'a SkillRegistry,
    pub(crate) pinned_skills: &'a [String],
    pub(crate) plugins: Option<&'a PluginManager>,
    pub(crate) trigger: CompactionTrigger,
    pub(crate) focus: Option<&'a str>,
    pub(crate) hook_guidance: Option<&'a str>,
}

/// Runs compaction on `messages`, returning the replacement message vector and outcome metadata.
pub(crate) async fn compact_messages(
    req: &CompactRequest<'_>,
    messages: &[Message],
    prior_summary: Option<&str>,
) -> Result<(Vec<Message>, CompactionOutcome), CompactionError> {
    let cut = find_cut_point(messages, req.config.keep_recent_tokens)
        .ok_or(CompactionError::NothingToCompact)?;
    let compactor = req
        .plugins
        .and_then(PluginManager::find_compactor)
        .ok_or(CompactionError::Unavailable)?;

    let prefix = &messages[..cut];
    let kept = &messages[cut..];

    let active_skills =
        extract_active_skills_block_excluding(prefix, prior_summary, req.skills, req.pinned_skills);
    let subagent_outputs = extract_subagent_outputs_block(prefix, prior_summary);
    let previous_summary = prior_summary
        .map(strip_envelope_blocks)
        .filter(|summary| !summary.is_empty());
    let messages_to_summarize = if prior_summary.is_some() {
        &prefix[1..]
    } else {
        prefix
    };
    if messages_to_summarize.is_empty() && previous_summary.is_none() {
        return Err(CompactionError::NothingToCompact);
    }

    let prompt_append = req
        .config
        .compact_prompt_append
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let params = CompactionRpcParams {
        messages: messages_to_summarize.to_vec(),
        previous_summary,
        focus: req.focus.map(ToOwned::to_owned),
        hook_guidance: req.hook_guidance.map(ToOwned::to_owned),
        trigger: req.trigger.as_str().to_owned(),
        model: req.model.to_owned(),
        cwd: Some(req.cwd.to_path_buf()),
        trusted: Some(req.trusted),
        prompt_file: req.config.prompt_file.clone(),
        prompt_override: req.config.prompt.clone(),
        prompt_append,
    };

    let result = compactor.compact(&params).await?;
    let trimmed = result.summary.trim();
    if trimmed.is_empty() {
        return Err(CompactionError::EmptySummary);
    }

    let wrapped = wrap_compaction_summary(
        trimmed,
        active_skills.as_deref(),
        subagent_outputs.as_deref(),
    );

    let mut next_messages = Vec::with_capacity(kept.len() + 1);
    next_messages.push(Message::user(wrapped.clone()));
    next_messages.extend_from_slice(kept);

    let outcome = CompactionOutcome {
        before_messages: messages.len(),
        after_messages: next_messages.len(),
        summary: wrapped,
        trigger: req.trigger,
        compacted_prefix_len: cut,
    };

    Ok((next_messages, outcome))
}

fn strip_envelope_blocks(text: &str) -> String {
    let mut cleaned = text.to_owned();
    for (open, close) in [
        (ACTIVE_SKILLS_OPEN_TAG, ACTIVE_SKILLS_CLOSE_TAG),
        (SUBAGENT_OUTPUTS_OPEN_TAG, SUBAGENT_OUTPUTS_CLOSE_TAG),
    ] {
        cleaned = strip_blocks(&cleaned, |rest| {
            let start = rest.find(open)?;
            let after_open = start + open.len();
            let end = after_open + rest[after_open..].find(close)? + close.len();
            Some(start..end)
        });
    }
    strip_blocks(&cleaned, |rest| archive_pointer_ranges(rest).next())
}

fn strip_blocks(text: &str, find_block: impl Fn(&str) -> Option<Range<usize>>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(range) = find_block(rest) {
        let before = rest[..range.start].trim_end();
        let after = rest[range.end..].trim_start();
        if !before.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(before);
        }
        rest = after;
    }

    let tail = rest.trim();
    if !tail.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(tail);
    }

    out
}

fn archive_pointer_ranges(text: &str) -> impl Iterator<Item = Range<usize>> {
    text.match_indices(ARCHIVED_TRANSCRIPT_PREFIX)
        .filter_map(|(start, prefix)| {
            let attrs = &text[start + prefix.len()..];
            if !attrs.as_bytes().first()?.is_ascii_whitespace() {
                return None;
            }
            let end = attrs.find(['<', '>'])? + 1;
            attrs[..end]
                .ends_with("/>")
                .then_some(start..start + prefix.len() + end)
        })
}

fn wrap_compaction_summary(
    body: &str,
    active_skills: Option<&str>,
    subagent_outputs: Option<&str>,
) -> String {
    let mut sections = vec![body];
    if let Some(skills) = active_skills
        .map(str::trim)
        .filter(|skills| !skills.is_empty())
    {
        sections.push(skills);
    }
    if let Some(outputs) = subagent_outputs
        .map(str::trim)
        .filter(|outputs| !outputs.is_empty())
    {
        sections.push(outputs);
    }

    let content = sections.join("\n\n");
    formatdoc! {"
        {SUMMARY_OPEN_TAG}
        {content}
        {SUMMARY_CLOSE_TAG}"
    }
}

/// Inserts an `<archived-transcript ... />` pointer inside a wrapped `<compaction-summary>` block.
pub(crate) fn attach_archive_pointer(
    summary: &str,
    session_id: &str,
    start_seq: i64,
    end_seq: i64,
) -> String {
    let pointer = format_archive_pointer(session_id, start_seq, end_seq);
    let Some(prefix) = summary.trim_end().strip_suffix(SUMMARY_CLOSE_TAG) else {
        return formatdoc! {"
            {summary}

            {pointer}"
        };
    };
    let prefix = prefix.trim_end();
    formatdoc! {"
        {prefix}

        {pointer}
        {SUMMARY_CLOSE_TAG}"
    }
}

/// Rewrites the trailing host-generated `<archived-transcript ... />` pointer targeting
/// `from_session_id` to point at `to_session_id`, preserving sequence ranges and surrounding
/// summary text.
pub fn rewrite_archive_pointer_session(
    summary: &str,
    from_session_id: &str,
    to_session_id: &str,
) -> String {
    if from_session_id == to_session_id || !summary.contains(ARCHIVED_TRANSCRIPT_PREFIX) {
        return summary.to_owned();
    }

    let Some(range) = archive_pointer_ranges(summary).last() else {
        return summary.to_owned();
    };
    let trailing = summary[range.end..].trim();
    if !trailing.is_empty() && trailing != SUMMARY_CLOSE_TAG {
        return summary.to_owned();
    }

    let tag = &summary[range.clone()];
    let Some(session_range) = find_xml_attr_value_range(tag, "session") else {
        return summary.to_owned();
    };
    if unescape_xml_attr(&tag[session_range.clone()]) != from_session_id {
        return summary.to_owned();
    }

    let rewritten = if let Some((start_seq, end_seq)) =
        extract_xml_attr(tag, "seq").and_then(|raw| parse_seq_range(&raw))
    {
        format_archive_pointer(to_session_id, start_seq, end_seq)
    } else {
        let escaped_from = escape_xml_attr(from_session_id);
        let escaped_to = escape_xml_attr(to_session_id);
        let mut updated = String::with_capacity(tag.len());
        updated.push_str(&tag[..session_range.start]);
        updated.push_str(&escaped_to);
        updated.push_str(&tag[session_range.end..]);
        if let Some(command_range) = find_xml_attr_value_range(&updated, "command") {
            let expected = format!("ox sessions show {escaped_from} --full");
            if updated[command_range.clone()] == expected {
                let mut with_command = String::with_capacity(updated.len());
                with_command.push_str(&updated[..command_range.start]);
                with_command.push_str("ox sessions show ");
                with_command.push_str(&escaped_to);
                with_command.push_str(" --full");
                with_command.push_str(&updated[command_range.end..]);
                updated = with_command;
            }
        }
        updated
    };

    let mut out = String::with_capacity(summary.len());
    out.push_str(&summary[..range.start]);
    out.push_str(&rewritten);
    out.push_str(&summary[range.end..]);
    out
}

fn format_archive_pointer(session_id: &str, start_seq: i64, end_seq: i64) -> String {
    let escaped_id = escape_xml_attr(session_id);
    format!(
        r#"<archived-transcript session="{escaped_id}" seq="{start_seq}..={end_seq}" command="ox sessions show {escaped_id} --full" />"#
    )
}

fn extract_summary_envelope(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix(SUMMARY_OPEN_TAG)?
        .strip_suffix(SUMMARY_CLOSE_TAG)?;
    Some(inner.trim())
}

fn extract_tag_inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].rfind(close)? + start;
    Some(text[start..end].trim())
}

struct ArchivedTranscriptPointer {
    start: usize,
    session_id: Option<String>,
    seq_range: Option<(i64, i64)>,
}

fn extract_archived_transcript_pointer(text: &str) -> Option<ArchivedTranscriptPointer> {
    let Range { start, end } = archive_pointer_ranges(text).last()?;
    if !text[end..].trim().is_empty() {
        return None;
    }
    let tag = &text[start..end];

    let session_id = extract_xml_attr(tag, "session");
    let seq_range = extract_xml_attr(tag, "seq").and_then(|raw| parse_seq_range(&raw));
    Some(ArchivedTranscriptPointer {
        start,
        session_id,
        seq_range,
    })
}

fn find_xml_attr_value_range(tag: &str, name: &str) -> Option<Range<usize>> {
    let marker = format!(r#"{name}=""#);
    let mut search_from = 0;
    while let Some(offset) = tag[search_from..].find(&marker) {
        let pos = search_from + offset;
        let boundary_ok = pos > 0 && tag.as_bytes()[pos - 1].is_ascii_whitespace();
        let value_start = pos + marker.len();
        if boundary_ok {
            let value_end = tag[value_start..].find('"')? + value_start;
            return Some(value_start..value_end);
        }
        search_from = value_start;
    }
    None
}

fn extract_xml_attr(tag: &str, name: &str) -> Option<String> {
    let range = find_xml_attr_value_range(tag, name)?;
    let value = &tag[range];
    if value.is_empty() {
        None
    } else {
        Some(unescape_xml_attr(value))
    }
}

fn unescape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn parse_seq_range(raw: &str) -> Option<(i64, i64)> {
    let (start, end) = raw.split_once("..=")?;
    let start = start.trim().parse::<i64>().ok()?;
    let end = end.trim().parse::<i64>().ok()?;
    if start <= end {
        Some((start, end))
    } else {
        None
    }
}

fn collect_skill_tag_names(text: &str, out: &mut BTreeSet<String>) {
    let marker = r#"<skill name=""#;
    let close_tag = "</skill>";
    let mut search_from = 0;

    while let Some(offset) = text[search_from..].find(marker) {
        let pos = search_from + offset;
        let name_start = pos + marker.len();
        search_from = name_start;

        if pos > 0 && text.as_bytes()[pos - 1] != b'\n' {
            continue;
        }

        let after_name_start = &text[name_start..];
        let Some(quote_offset) = after_name_start.find('"') else {
            break;
        };
        let name = &after_name_start[..quote_offset];
        let after_quote = &after_name_start[quote_offset + 1..];

        let Some(after_open) = after_quote.strip_prefix('>') else {
            continue;
        };
        if !after_open.is_empty() && !after_open.starts_with('\n') {
            continue;
        }

        let Some(close_offset) = after_open.find(close_tag) else {
            continue;
        };
        if !name.is_empty() && !name.contains('\n') {
            out.insert(unescape_xml_attr(name));
        }

        let after_open_start = name_start + quote_offset + 2;
        search_from = after_open_start + close_offset + close_tag.len();
    }
}

#[cfg(test)]
mod tests;
