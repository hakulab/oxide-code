//! Conversation history compaction, file / skill preservation, and plugin dispatch.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use futures_util::StreamExt as _;
use indoc::{formatdoc, indoc};
use serde_json::Value;
use thiserror::Error;

use crate::budget::{allocate_fair_budgets, truncate_chars_with_marker};
use crate::client::{ClientError, Request, ResponseEvent, Wire};
use crate::config::CompactionConfig;
use crate::message::{ContentBlock, Message, Role};
use crate::plugin::{CompactionRpcParams, PluginManager};
use crate::prompt::render_template;
use crate::session::{SessionError, is_user_turn};
use crate::skills::{SkillActivation, SkillRegistry, format_skill_block};
use crate::tools::ToolRegistry;

/// Opening sentinel tag wrapping a persisted compaction summary message.
pub const SUMMARY_OPEN_TAG: &str = "<compaction-summary>";

/// Closing sentinel tag wrapping a persisted compaction summary message.
pub const SUMMARY_CLOSE_TAG: &str = "</compaction-summary>";

/// Maximum total characters of active on-demand skill bodies preserved across compaction.
pub const MAX_PRESERVED_SKILLS_CHARS: usize = 16_000;

/// Maximum total characters of active deferred tool schemas preserved across compaction.
pub const MAX_PRESERVED_DEFERRED_TOOL_SCHEMA_CHARS: usize = 8_000;

/// Maximum total characters of tool output bodies included in a compaction transcript.
pub const MAX_COMPACTION_TOOL_OUTPUTS_CHARS: usize = 64_000;

const MODIFIED_FILES_TAG: &str = "modified-files";
const READ_FILES_TAG: &str = "read-files";
const ACTIVE_SKILLS_TAG: &str = "active-skills";
const ARCHIVED_TRANSCRIPT_PREFIX: &str = "<archived-transcript";

const MIN_PRESERVED_SKILL_CHARS: usize = 64;
const TRUNCATION_MARKER: &str = "\n[truncated]";

const ATTACHMENT_TOKEN_ESTIMATE: u64 = 256;

const COMPACTION_SECTIONS: &str = indoc! {"
    ## Goal

    What the user is trying to accomplish.

    ## Progress

    Completed work, key decisions, and verified facts.

    ## Remaining

    Open tasks, blockers, and next steps.

    ## Constraints

    Explicit user requirements, conventions, or pitfalls to preserve."
};

/// Reason a compaction run was initiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    /// Explicitly requested by the user (for example via `/compact`).
    Manual,
    /// Triggered automatically when context fill reached the configured threshold.
    Auto,
}

impl CompactionTrigger {
    /// Returns the lowercase wire / persistence name (`"manual"` or `"auto"`).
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
    /// The summarizer produced an empty or whitespace-only summary.
    #[error("compaction summarizer returned an empty summary")]
    EmptySummary,
    /// Failed to read a custom compaction prompt file.
    #[error("failed to read compaction prompt file {path}: {source}")]
    PromptFile {
        /// Path to the unreadable prompt file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Underlying LLM wire error while generating a summary.
    #[error(transparent)]
    Wire(#[from] ClientError),
    /// Session persistence error while recording the compaction boundary.
    #[error(transparent)]
    Session(#[from] SessionError),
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

/// Estimates the approximate token count of `message` using `chars / 4` plus a fixed allowance per
/// attachment.
pub fn estimate_message_tokens(message: &Message) -> u64 {
    let mut chars: u64 = 0;
    let mut attachment_tokens: u64 = 0;

    for block in &message.content {
        match block {
            ContentBlock::Text { text } | ContentBlock::Reasoning { text, .. } => {
                chars = chars.saturating_add(text.chars().count() as u64);
            }

            ContentBlock::RedactedReasoning { data } => {
                chars = chars.saturating_add(data.chars().count() as u64);
            }

            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                chars = chars.saturating_add(name.chars().count() as u64);
                chars = chars.saturating_add(arguments.to_string().chars().count() as u64);
            }

            ContentBlock::ToolResult { content, .. } => {
                chars = chars.saturating_add(content.chars().count() as u64);
            }

            ContentBlock::Attachment { .. } => {
                attachment_tokens = attachment_tokens.saturating_add(ATTACHMENT_TOKEN_ESTIMATE);
            }
        }
    }

    (chars / 4).saturating_add(attachment_tokens)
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
    if first.role != Role::User {
        return None;
    }
    for block in &first.content {
        if let ContentBlock::Text { text } = block
            && let Some(inner) = extract_tag_inner(text, SUMMARY_OPEN_TAG, SUMMARY_CLOSE_TAG)
        {
            return Some(inner);
        }
    }
    None
}

/// Parses a `<compaction-summary>` message into its summary body and optional archival pointer.
///
/// Returns `None` when `text` does not contain a `<compaction-summary>...</compaction-summary>`
/// block.
pub fn parse_compaction_summary(text: &str) -> Option<CompactionSummaryView> {
    let inner = extract_tag_inner(text, SUMMARY_OPEN_TAG, SUMMARY_CLOSE_TAG)?;
    let Some(pointer) = extract_archived_transcript_pointer(inner) else {
        return Some(CompactionSummaryView {
            summary: inner.to_owned(),
            archived_session_id: None,
            archived_seq_range: None,
        });
    };

    let before = inner[..pointer.start].trim_end();
    let after = inner[pointer.end..].trim_start();
    let summary = match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => before.to_owned(),
        (true, false) => after.to_owned(),
        (false, false) => format!("{before}\n\n{after}"),
    };

    Some(CompactionSummaryView {
        summary,
        archived_session_id: pointer.session_id,
        archived_seq_range: pointer.seq_range,
    })
}

/// Resolves the compaction system prompt with precedence:
/// `<cwd>/.ox/prompts/compact.md` > `config.prompt_file` > `config.prompt` > built-in template.
///
/// Custom templates are rendered through [`render_template`] with `{{default}}` and `{{cwd}}`.
pub fn resolve_compaction_prompt(
    cwd: &Path,
    config: &CompactionConfig,
    is_incremental: bool,
) -> Result<String, CompactionError> {
    resolve_compaction_prompt_with_model(cwd, None, config, is_incremental)
}

/// Resolves the compaction system prompt with precedence:
/// `<cwd>/.ox/prompts/compact.md` > `config.prompt_file` > `config.prompt` > built-in template.
///
/// Custom templates are rendered through [`render_template`] with `{{default}}`, `{{cwd}}`, and
/// (when provided) `{{model}}`.
pub fn resolve_compaction_prompt_with_model(
    cwd: &Path,
    model: Option<&str>,
    config: &CompactionConfig,
    is_incremental: bool,
) -> Result<String, CompactionError> {
    let default_prompt = default_compaction_prompt(is_incremental);
    let cwd_str = cwd.to_string_lossy();
    let mut vars = vec![
        ("default", default_prompt.as_str()),
        ("cwd", cwd_str.as_ref()),
    ];
    if let Some(model) = model {
        vars.push(("model", model));
    }

    let project_prompt = cwd.join(".ox/prompts/compact.md");
    if project_prompt.is_file() {
        let template = std::fs::read_to_string(&project_prompt).map_err(|source| {
            CompactionError::PromptFile {
                path: project_prompt,
                source,
            }
        })?;
        return Ok(render_template(&template, &vars));
    }

    if let Some(prompt_file) = &config.prompt_file {
        let resolved = if prompt_file.is_absolute() {
            prompt_file.clone()
        } else {
            cwd.join(prompt_file)
        };
        let template =
            std::fs::read_to_string(&resolved).map_err(|source| CompactionError::PromptFile {
                path: resolved,
                source,
            })?;
        return Ok(render_template(&template, &vars));
    }

    if let Some(prompt) = config.prompt.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(render_template(prompt, &vars));
    }

    Ok(default_prompt)
}

fn default_compaction_prompt(is_incremental: bool) -> String {
    if is_incremental {
        formatdoc! {"
            You are updating an existing compaction summary with newly completed conversation turns. Merge the previous summary and the new turns into a single up-to-date structured handoff with these sections:

            {COMPACTION_SECTIONS}

            Drop obsolete details, preserve exact file paths, symbol names, commands, and error messages, and omit raw tool output dumps.
        "}
    } else {
        formatdoc! {"
            You are compacting an ongoing coding agent conversation so work can continue without losing critical state. Summarize the conversation into a concise, structured handoff with these sections:

            {COMPACTION_SECTIONS}

            Preserve exact file paths, symbol names, commands, and error messages. Omit raw tool output dumps and redundant chatter.
        "}
    }
}

/// Deterministic file sets extracted from compacted tool calls and any prior summary.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExtractedFiles {
    /// Files created or modified during the compacted prefix.
    pub modified: BTreeSet<String>,
    /// Files read (and not modified) during the compacted prefix.
    pub read: BTreeSet<String>,
}

/// Extracts modified and read file paths from `prefix` and an optional `prior_summary`.
pub fn extract_files(prefix: &[Message], prior_summary: Option<&str>) -> ExtractedFiles {
    let mut files = ExtractedFiles::default();

    if let Some(prior) = prior_summary {
        if let Some(section) = extract_xml_block(prior, MODIFIED_FILES_TAG) {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.modified.insert(line.to_owned());
            }
        }
        if let Some(section) = extract_xml_block(prior, READ_FILES_TAG) {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.read.insert(line.to_owned());
            }
        }
    }

    for msg in prefix {
        for block in &msg.content {
            let ContentBlock::ToolCall {
                name, arguments, ..
            } = block
            else {
                continue;
            };
            let Some(path) = extract_path_arg(arguments) else {
                continue;
            };
            match name.as_str() {
                "write" | "edit" | "multi_edit" | "patch" | "apply_patch" => {
                    files.modified.insert(path.to_owned());
                }

                "read" | "view" | "read_file" => {
                    files.read.insert(path.to_owned());
                }

                _ => {}
            }
        }
    }

    for path in &files.modified {
        files.read.remove(path);
    }

    files
}

/// Collects on-demand skill names active in `prefix` or `prior_summary`, loads their bodies from
/// `skills` (skipping [`SkillActivation::Always`] skills), and formats an `<active-skills>` block
/// bounded by [`MAX_PRESERVED_SKILLS_CHARS`].
pub fn extract_active_skills_block(
    prefix: &[Message],
    prior_summary: Option<&str>,
    skills: &SkillRegistry,
) -> Option<String> {
    let names = collect_active_skill_names(prefix, prior_summary);
    format_active_skills_block(&names, skills)
}

fn collect_active_skill_names(prefix: &[Message], prior_summary: Option<&str>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();

    if let Some(prior) = prior_summary
        && let Some(section) = extract_xml_block(prior, ACTIVE_SKILLS_TAG)
    {
        collect_skill_tag_names(section, &mut names);
    }

    for msg in prefix {
        for block in &msg.content {
            match block {
                ContentBlock::ToolCall {
                    name, arguments, ..
                } if name == "load_skill" => {
                    if let Some(skill_name) = arguments.get("name").and_then(Value::as_str) {
                        names.insert(skill_name.to_owned());
                    }
                }

                ContentBlock::ToolResult { content, .. } | ContentBlock::Text { text: content } => {
                    collect_skill_tag_names(content, &mut names);
                }

                _ => {}
            }
        }
    }

    names
}

fn format_active_skills_block(names: &BTreeSet<String>, skills: &SkillRegistry) -> Option<String> {
    format_active_skills_block_with_budget(names, skills, MAX_PRESERVED_SKILLS_CHARS)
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

    Some(format_xml_block(ACTIVE_SKILLS_TAG, &entries))
}

/// Prunes active deferred tools after compaction using greedy selection over their serialized
/// [`ToolSpec`](crate::message::ToolSpec) character lengths.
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
    let mut candidates: Vec<(String, usize, usize)> = active
        .iter()
        .filter_map(|(name, &last_used_turn)| {
            let spec = tools.get(name)?.spec();
            if !spec.deferred {
                return None;
            }
            let len = serde_json::to_string(&spec).map_or(0, |s| s.chars().count());
            Some((name.clone(), last_used_turn, len))
        })
        .collect();

    if candidates.is_empty() {
        return BTreeMap::new();
    }

    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut used = 0usize;
    let mut kept = BTreeMap::new();
    for (name, last_used_turn, len) in candidates {
        if used.saturating_add(len) <= max_chars {
            used += len;
            kept.insert(name, last_used_turn);
        }
    }
    kept
}

/// Parameters for executing a compaction pass over a conversation history.
pub(crate) struct CompactRequest<'a> {
    pub(crate) wire: &'a dyn Wire,
    pub(crate) model: &'a str,
    pub(crate) cwd: &'a Path,
    pub(crate) config: &'a CompactionConfig,
    pub(crate) skills: &'a SkillRegistry,
    pub(crate) plugins: Option<&'a PluginManager>,
    pub(crate) trigger: CompactionTrigger,
    pub(crate) focus: Option<&'a str>,
    pub(crate) hook_guidance: Option<&'a str>,
}

/// Runs compaction on `messages`, returning the replacement message vector and outcome metadata.
pub(crate) async fn compact_messages(
    req: &CompactRequest<'_>,
    messages: &[Message],
) -> Result<(Vec<Message>, CompactionOutcome), CompactionError> {
    let cut = find_cut_point(messages, req.config.keep_recent_tokens)
        .ok_or(CompactionError::NothingToCompact)?;

    let prefix = &messages[..cut];
    let kept = &messages[cut..];
    let prior_summary = extract_prior_summary(prefix);
    let is_incremental = prior_summary.is_some();

    let raw_summary = summarize_prefix(req, prefix, prior_summary, is_incremental).await?;
    let trimmed = raw_summary.trim();
    if trimmed.is_empty() {
        return Err(CompactionError::EmptySummary);
    }

    let files = extract_files(prefix, prior_summary);
    let skills_block = extract_active_skills_block(prefix, prior_summary, req.skills);
    let wrapped = wrap_summary(trimmed, &files, skills_block.as_deref());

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

async fn summarize_prefix(
    req: &CompactRequest<'_>,
    prefix: &[Message],
    prior_summary: Option<&str>,
    is_incremental: bool,
) -> Result<String, CompactionError> {
    if let Some(compactor) = req.plugins.and_then(PluginManager::find_compactor) {
        let params = CompactionRpcParams {
            messages: prefix.to_vec(),
            previous_summary: prior_summary.map(ToOwned::to_owned),
            focus: req.focus.map(ToOwned::to_owned),
            hook_guidance: req.hook_guidance.map(ToOwned::to_owned),
            trigger: req.trigger.as_str().to_owned(),
            model: req.model.to_owned(),
        };
        match compactor.compact(&params).await {
            Ok(result) if !result.summary.trim().is_empty() => return Ok(result.summary),

            Ok(_) => {
                tracing::warn!(
                    plugin = %compactor.manifest().name,
                    "compaction plugin returned empty summary, falling back to built-in summarizer"
                );
            }

            Err(err) => {
                tracing::warn!(
                    plugin = %compactor.manifest().name,
                    error = %err,
                    "compaction plugin failed, falling back to built-in summarizer"
                );
            }
        }
    }

    let system_prompt =
        resolve_compaction_prompt_with_model(req.cwd, Some(req.model), req.config, is_incremental)?;
    let transcript = format_transcript(prefix, req.focus, req.hook_guidance);
    let wire_req = Request {
        model: req.model.to_owned(),
        system: Some(system_prompt),
        messages: vec![Message::user(transcript)],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
    };

    let mut stream = req.wire.stream(wire_req).await?;
    let mut summary = String::new();
    while let Some(item) = stream.next().await {
        if let ResponseEvent::TextDelta(text) = item? {
            summary.push_str(&text);
        }
    }

    Ok(summary)
}

fn format_transcript(
    prefix: &[Message],
    focus: Option<&str>,
    hook_guidance: Option<&str>,
) -> String {
    let tool_result_lengths: Vec<usize> = prefix
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.chars().count()),
            _ => None,
        })
        .collect();
    let tool_result_budgets =
        allocate_fair_budgets(&tool_result_lengths, MAX_COMPACTION_TOOL_OUTPUTS_CHARS);
    let mut tool_result_idx = 0usize;

    let mut out = String::new();
    for msg in prefix {
        let role = match msg.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
        };
        _ = writeln!(out, "[{role}]");
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    _ = writeln!(out, "{text}");
                }

                ContentBlock::Reasoning { .. } | ContentBlock::RedactedReasoning { .. } => {}

                ContentBlock::ToolCall {
                    name, arguments, ..
                } => {
                    _ = writeln!(out, "ToolCall({name}): {arguments}");
                }

                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let status = if *is_error { "error" } else { "ok" };
                    let budget = tool_result_budgets[tool_result_idx];
                    tool_result_idx += 1;
                    let rendered = truncate_chars_with_marker(content, budget, TRUNCATION_MARKER);
                    _ = writeln!(out, "ToolResult({call_id}, {status}): {rendered}");
                }

                ContentBlock::Attachment {
                    media_type,
                    filename,
                    ..
                } => {
                    let label = filename.as_deref().unwrap_or("unnamed");
                    _ = writeln!(out, "[Attachment: {label} ({media_type})]");
                }
            }
        }
        out.push('\n');
    }

    if let Some(guidance) = hook_guidance.filter(|s| !s.trim().is_empty()) {
        _ = writeln!(out, "Additional compaction guidance:\n{guidance}\n");
    }
    if let Some(focus) = focus.filter(|s| !s.trim().is_empty()) {
        _ = writeln!(out, "User focus instructions:\n{focus}");
    }

    out
}

fn wrap_summary(body: &str, files: &ExtractedFiles, skills_block: Option<&str>) -> String {
    let mut sections = vec![body.to_owned()];

    if !files.modified.is_empty() {
        let list = files
            .modified
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format_xml_block(MODIFIED_FILES_TAG, &list));
    }

    if !files.read.is_empty() {
        let list = files.read.iter().cloned().collect::<Vec<_>>().join("\n");
        sections.push(format_xml_block(READ_FILES_TAG, &list));
    }

    if let Some(skills) = skills_block {
        sections.push(skills.to_owned());
    }

    let joined = sections.join("\n\n");
    formatdoc! {"
        {SUMMARY_OPEN_TAG}
        {joined}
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
    let escaped_id = escape_xml_attr(session_id);
    let pointer = format!(
        r#"<archived-transcript session="{escaped_id}" seq="{start_seq}..={end_seq}" command="ox sessions show {escaped_id} --full" />"#
    );
    let Some(prefix) = summary.trim_end().strip_suffix(SUMMARY_CLOSE_TAG) else {
        return format!("{summary}\n\n{pointer}");
    };
    let prefix = prefix.trim_end();
    format!("{prefix}\n\n{pointer}\n{SUMMARY_CLOSE_TAG}")
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn format_xml_block(tag: &str, body: &str) -> String {
    formatdoc! {"
        <{tag}>
        {body}
        </{tag}>"
    }
}

fn extract_xml_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    extract_tag_inner(text, &open, &close)
}

fn extract_tag_inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)? + start;
    Some(text[start..end].trim())
}

struct ArchivedTranscriptPointer {
    start: usize,
    end: usize,
    session_id: Option<String>,
    seq_range: Option<(i64, i64)>,
}

fn extract_archived_transcript_pointer(text: &str) -> Option<ArchivedTranscriptPointer> {
    let start = text.rfind(ARCHIVED_TRANSCRIPT_PREFIX)?;
    let rest = &text[start..];
    let close_offset = rest.find("/>")?;
    let end = start + close_offset + 2;
    let tag = &text[start..end];

    let session_id = extract_xml_attr(tag, "session");
    let seq_range = extract_xml_attr(tag, "seq").and_then(|raw| parse_seq_range(&raw));
    Some(ArchivedTranscriptPointer {
        start,
        end,
        session_id,
        seq_range,
    })
}

fn extract_xml_attr(tag: &str, name: &str) -> Option<String> {
    let marker = format!(r#"{name}=""#);
    let start = tag.find(&marker)? + marker.len();
    let end = tag[start..].find('"')? + start;
    let value = &tag[start..end];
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
    let (start, end) = raw.split_once("..=").or_else(|| raw.split_once(".."))?;
    let start = start.trim().parse::<i64>().ok()?;
    let end = end.trim().parse::<i64>().ok()?;
    if start <= end {
        Some((start, end))
    } else {
        None
    }
}

fn extract_path_arg(arguments: &Value) -> Option<&str> {
    crate::agent::extract_file_path(arguments)
}

fn collect_skill_tag_names(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    let marker = r#"<skill name=""#;
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        let Some(end) = after.find('"') else {
            break;
        };
        let name = &after[..end];
        if !name.is_empty() {
            out.insert(name.to_owned());
        }
        rest = &after[end + 1..];
    }
}

#[cfg(test)]
mod tests;
