//! Conversation history compaction boundaries, skill preservation, and plugin dispatch.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use indoc::formatdoc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::attachments::decoded_base64_len;
use crate::budget::{allocate_fair_budgets, truncate_chars_with_marker};
use crate::config::CompactionConfig;
use crate::escape_xml_attr;
use crate::message::{AttachmentSource, ContentBlock, Message, Role, ToolSpec};
use crate::plugin::{
    CompactionRpcParams, PluginError, PluginManager, WireAttachmentSource, WireContentBlock,
    WireMessage, WireRole,
};
use crate::session::{SessionError, is_user_turn};
use crate::skills::{SkillActivation, SkillRegistry, format_skill_block};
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
const MODIFIED_FILES_OPEN_TAG: &str = "<modified-files>";
const MODIFIED_FILES_CLOSE_TAG: &str = "</modified-files>";
const READ_FILES_OPEN_TAG: &str = "<read-files>";
const READ_FILES_CLOSE_TAG: &str = "</read-files>";
const SUBAGENT_OUTPUTS_OPEN_TAG: &str = "<subagent-outputs>";
const SUBAGENT_OUTPUTS_CLOSE_TAG: &str = "</subagent-outputs>";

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
    /// Remote daemon or host compaction failure carrying the server error message.
    #[error("{0}")]
    Failed(String),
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

/// Preserved non-error subagent output carried across conversation compaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactedSubagentOutput {
    /// Optional subagent profile name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Sanitized single-line task description.
    pub task: String,
    /// Preserved subagent output text.
    pub output: String,
}

/// Host-tracked structured metadata for a compaction summary [`Message`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionMetadata {
    /// Plain Markdown summary body without XML wrapper or metadata blocks.
    pub summary: String,
    /// Owning session identifier for the archived transcript pointer, when persisted.
    pub archived_session_id: Option<String>,
    /// Inclusive `(start_seq, end_seq)` range covered by the archived transcript, when persisted.
    pub archived_seq_range: Option<(i64, i64)>,
    /// Pre-formatted `<active-skills>` XML block carried across compaction, when present.
    pub active_skills_block: Option<String>,
    /// Preserved non-error subagent outputs carried across compaction.
    pub subagent_outputs: Vec<CompactedSubagentOutput>,
    /// Sorted file paths modified during compacted turns.
    pub modified_files: Vec<String>,
    /// Sorted file paths read (and not modified) during compacted turns.
    pub read_files: Vec<String>,
}

/// Result of a successful compaction run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    /// Number of messages before compaction.
    pub before_messages: usize,
    /// Number of messages after compaction (including the summary message).
    pub after_messages: usize,
    /// Final rendered compaction summary inserted at the start of the active history.
    pub summary: String,
    /// Structured compaction metadata persisted and attached to the leading summary message.
    pub metadata: CompactionMetadata,
    /// Trigger that initiated compaction.
    pub trigger: CompactionTrigger,
    /// Number of leading messages replaced by the summary.
    pub compacted_prefix_len: usize,
    /// Host-tracked on-demand skill names carried forward in the compaction summary.
    pub active_skills: Vec<String>,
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

/// Returns `true` when `messages[0]` is a host-tracked compaction summary message.
#[must_use]
pub fn has_leading_compaction_summary(messages: &[Message]) -> bool {
    messages.first().is_some_and(|msg| msg.compaction.is_some())
}

/// Collects host-tracked on-demand skill names active in `prefix`, loads their bodies from
/// `skills` (skipping [`SkillActivation::Always`] skills), and formats an `<active-skills>` block
/// bounded by [`MAX_PRESERVED_SKILLS_CHARS`].
pub fn extract_active_skills_block(prefix: &[Message], skills: &SkillRegistry) -> Option<String> {
    extract_active_skills_excluding(prefix, skills, &[]).0
}

pub(crate) fn extract_active_skills_excluding(
    prefix: &[Message],
    skills: &SkillRegistry,
    pinned_skills: &[String],
) -> (Option<String>, Vec<String>) {
    let mut names = collect_active_skill_names(prefix);
    for pinned in pinned_skills {
        names.remove(pinned.trim());
    }
    format_active_skills_block_with_budget(&names, skills, MAX_PRESERVED_SKILLS_CHARS)
}

/// Collects host-tracked skill names already loaded in the active conversation history.
///
/// Skips a leading compaction summary message so skills preserved across compaction can re-fire on
/// matching tool calls in the post-compaction epoch.
pub(crate) fn collect_loaded_skill_names(messages: &[Message]) -> BTreeSet<String> {
    let active_messages = if has_leading_compaction_summary(messages) {
        &messages[1..]
    } else {
        messages
    };
    collect_active_skill_names(active_messages)
}

fn collect_active_skill_names(messages: &[Message]) -> BTreeSet<String> {
    messages
        .iter()
        .flat_map(|msg| msg.loaded_skills.iter().cloned())
        .collect()
}

fn format_active_skills_block_with_budget(
    names: &BTreeSet<String>,
    skills: &SkillRegistry,
    max_chars: usize,
) -> (Option<String>, Vec<String>) {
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
        return (None, Vec::new());
    }

    let preserved_skills: Vec<String> = loaded.iter().map(|(name, _)| (*name).to_owned()).collect();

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

    (
        Some(formatdoc! {"
            {ACTIVE_SKILLS_OPEN_TAG}
            {entries}
            {ACTIVE_SKILLS_CLOSE_TAG}"
        }),
        preserved_skills,
    )
}

/// Collects recent non-error subagent outputs from `prior_outputs` and `prefix`, retaining at most
/// [`MAX_PRESERVED_SUBAGENT_OUTPUTS`] entries.
#[must_use]
pub fn collect_subagent_outputs(
    prefix: &[Message],
    prior_outputs: &[CompactedSubagentOutput],
) -> Vec<CompactedSubagentOutput> {
    let mut entries = prior_outputs.to_vec();
    collect_prefix_subagent_outputs(prefix, &mut entries);

    if entries.len() > MAX_PRESERVED_SUBAGENT_OUTPUTS {
        let drop_count = entries.len() - MAX_PRESERVED_SUBAGENT_OUTPUTS;
        entries.drain(..drop_count);
    }

    entries
}

/// Formats `entries` into a `<subagent-outputs>` block budgeted fairly within
/// [`MAX_PRESERVED_SUBAGENT_CHARS`].
#[must_use]
pub fn format_subagent_outputs_block(entries: &[CompactedSubagentOutput]) -> Option<String> {
    format_subagent_outputs_block_with_budget(entries, MAX_PRESERVED_SUBAGENT_CHARS)
}

fn collect_prefix_subagent_outputs(prefix: &[Message], out: &mut Vec<CompactedSubagentOutput>) {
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
                    out.push(CompactedSubagentOutput {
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
    entries: &[CompactedSubagentOutput],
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
    pub(crate) session_id: Option<&'a str>,
    pub(crate) config: &'a CompactionConfig,
    pub(crate) skills: &'a SkillRegistry,
    pub(crate) pinned_skills: &'a [String],
    pub(crate) plugins: Option<&'a PluginManager>,
    pub(crate) trigger: CompactionTrigger,
    pub(crate) focus: Option<&'a str>,
    pub(crate) hook_guidance: Option<&'a str>,
}

/// Output of [`compact_messages`], carrying the replacement history and outcome metadata.
pub(crate) struct CompactOutput {
    pub(crate) next_messages: Vec<Message>,
    pub(crate) outcome: CompactionOutcome,
}

/// Runs compaction on `messages`, returning the replacement message vector and outcome metadata.
pub(crate) async fn compact_messages(
    req: &CompactRequest<'_>,
    messages: &[Message],
    prior: Option<&CompactionMetadata>,
) -> Result<CompactOutput, CompactionError> {
    let cut = find_cut_point(messages, req.config.keep_recent_tokens)
        .ok_or(CompactionError::NothingToCompact)?;
    let compactor = req
        .plugins
        .and_then(PluginManager::find_compactor)
        .ok_or(CompactionError::Unavailable)?;

    let prefix = &messages[..cut];
    let kept = &messages[cut..];

    let (active_skills_block, preserved_skills) =
        extract_active_skills_excluding(prefix, req.skills, req.pinned_skills);
    let prior_subagent_outputs = prior.map_or(&[][..], |meta| meta.subagent_outputs.as_slice());
    let subagent_outputs = collect_subagent_outputs(prefix, prior_subagent_outputs);
    let previous_summary = prior
        .map(|meta| meta.summary.trim())
        .filter(|summary| !summary.is_empty())
        .map(ToOwned::to_owned);
    let previous_modified_files = prior.map_or_else(Vec::new, |meta| meta.modified_files.clone());
    let previous_read_files = prior.map_or_else(Vec::new, |meta| meta.read_files.clone());
    let messages_to_summarize = if prior.is_some() {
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
        messages: messages_to_summarize
            .iter()
            .map(project_compaction_message)
            .collect(),
        previous_summary,
        previous_modified_files,
        previous_read_files,
        focus: req.focus.map(ToOwned::to_owned),
        hook_guidance: req.hook_guidance.map(ToOwned::to_owned),
        trigger: req.trigger.as_str().to_owned(),
        model: req.model.to_owned(),
        cwd: Some(req.cwd.to_path_buf()),
        trusted: Some(req.trusted),
        prompt_file: req.config.prompt_file.clone(),
        prompt_override: req.config.prompt.clone(),
        prompt_append,
        session_id: req.session_id.map(ToOwned::to_owned),
    };

    let result = compactor.compact(&params).await?;
    let trimmed = result.summary.trim();
    if trimmed.is_empty() {
        return Err(CompactionError::EmptySummary);
    }

    let metadata = CompactionMetadata {
        summary: trimmed.to_owned(),
        archived_session_id: None,
        archived_seq_range: None,
        active_skills_block,
        subagent_outputs,
        modified_files: result.modified_files,
        read_files: result.read_files,
    };
    let rendered = render_compaction_summary(&metadata);

    let mut next_messages = Vec::with_capacity(kept.len() + 1);
    next_messages.push(
        Message::user(rendered.clone())
            .with_loaded_skills(preserved_skills.clone())
            .with_compaction(metadata.clone()),
    );
    next_messages.extend_from_slice(kept);

    let outcome = CompactionOutcome {
        before_messages: messages.len(),
        after_messages: next_messages.len(),
        summary: rendered,
        metadata,
        trigger: req.trigger,
        compacted_prefix_len: cut,
        active_skills: preserved_skills,
    };

    Ok(CompactOutput {
        next_messages,
        outcome,
    })
}

fn project_compaction_message(message: &Message) -> WireMessage {
    let role = match message.role {
        Role::User => WireRole::User,
        Role::Assistant => WireRole::Assistant,
    };
    let content = message
        .content
        .iter()
        .map(project_compaction_block)
        .collect();
    WireMessage { role, content }
}

fn project_compaction_block(block: &ContentBlock) -> WireContentBlock {
    match block {
        ContentBlock::Text { text } => WireContentBlock::Text { text: text.clone() },

        ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } => {
            let wire_source = match source {
                AttachmentSource::Base64 { data } => WireAttachmentSource::Omitted {
                    size_bytes: Some(u64::try_from(decoded_base64_len(data)).unwrap_or(u64::MAX)),
                },
                AttachmentSource::BlobRef { sha256, size_bytes } => WireAttachmentSource::BlobRef {
                    sha256: sha256.clone(),
                    size_bytes: *size_bytes,
                },
            };
            WireContentBlock::Attachment {
                media_type: media_type.clone(),
                filename: filename.clone(),
                source: Some(wire_source),
            }
        }

        ContentBlock::Reasoning { text, signature } => WireContentBlock::Reasoning {
            text: text.clone(),
            signature: signature.clone(),
        },

        ContentBlock::RedactedReasoning { data } => {
            WireContentBlock::RedactedReasoning { data: data.clone() }
        }

        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            thought_signature,
        } => WireContentBlock::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            thought_signature: thought_signature.clone(),
        },

        ContentBlock::ToolResult {
            call_id,
            content,
            is_error,
        } => WireContentBlock::ToolResult {
            call_id: call_id.clone(),
            content: content.clone(),
            is_error: *is_error,
        },
    }
}

/// Renders a `<compaction-summary>` XML envelope one-way from structured [`CompactionMetadata`].
#[must_use]
pub fn render_compaction_summary(metadata: &CompactionMetadata) -> String {
    let mut sections = Vec::new();

    let body = metadata.summary.trim();
    if !body.is_empty() {
        sections.push(body.to_owned());
    }
    if let Some(modified) = format_file_list_block(
        MODIFIED_FILES_OPEN_TAG,
        MODIFIED_FILES_CLOSE_TAG,
        &metadata.modified_files,
    ) {
        sections.push(modified);
    }
    if let Some(read) = format_file_list_block(
        READ_FILES_OPEN_TAG,
        READ_FILES_CLOSE_TAG,
        &metadata.read_files,
    ) {
        sections.push(read);
    }
    if let Some(skills) = metadata
        .active_skills_block
        .as_deref()
        .map(str::trim)
        .filter(|skills| !skills.is_empty())
    {
        sections.push(skills.to_owned());
    }
    if let Some(outputs) = format_subagent_outputs_block(&metadata.subagent_outputs) {
        sections.push(outputs);
    }
    if let (Some(session_id), Some((start_seq, end_seq))) = (
        metadata.archived_session_id.as_deref(),
        metadata.archived_seq_range,
    ) {
        sections.push(format_archive_pointer(session_id, start_seq, end_seq));
    }

    let content = sections.join("\n\n");
    formatdoc! {"
        {SUMMARY_OPEN_TAG}
        {content}
        {SUMMARY_CLOSE_TAG}"
    }
}

fn format_file_list_block(open: &str, close: &str, files: &[String]) -> Option<String> {
    if files.is_empty() {
        return None;
    }

    let lines = files.join("\n");
    Some(formatdoc! {"
        {open}
        {lines}
        {close}"
    })
}

fn format_archive_pointer(session_id: &str, start_seq: i64, end_seq: i64) -> String {
    let escaped_id = escape_xml_attr(session_id);
    format!(
        r#"<archived-transcript session="{escaped_id}" seq="{start_seq}..={end_seq}" command="ox sessions show {escaped_id} --full" />"#
    )
}

#[cfg(test)]
mod tests;
