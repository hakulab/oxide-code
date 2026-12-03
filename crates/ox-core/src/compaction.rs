//! Conversation history compaction, file/skill preservation, and plugin dispatch.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use futures_util::StreamExt as _;
use indoc::{formatdoc, indoc};
use serde_json::Value;
use thiserror::Error;

use crate::client::{ClientError, Request, ResponseEvent, Wire};
use crate::config::CompactionConfig;
use crate::message::{ContentBlock, Message, Role};
use crate::plugin::{CompactionRpcParams, PluginManager};
use crate::session::{SessionError, is_user_turn};
use crate::skills::{SkillActivation, SkillRegistry};

/// Opening sentinel tag wrapping a persisted compaction summary message.
pub const SUMMARY_OPEN_TAG: &str = "<compaction-summary>";

/// Closing sentinel tag wrapping a persisted compaction summary message.
pub const SUMMARY_CLOSE_TAG: &str = "</compaction-summary>";

/// Maximum total characters of active on-demand skill bodies preserved across compaction.
pub const MAX_PRESERVED_SKILLS_CHARS: usize = 16_000;

const ATTACHMENT_TOKEN_ESTIMATE: u64 = 256;

const DEFAULT_COMPACTION_PROMPT: &str = indoc! {"
    You are compacting an ongoing coding agent conversation so work can continue without losing
    critical state. Summarize the conversation into a concise, structured handoff with these
    sections:
    - ## Goal: what the user is trying to accomplish
    - ## Progress: completed work, key decisions, and verified facts
    - ## Remaining: open tasks, blockers, and next steps
    - ## Constraints: explicit user requirements, conventions, or pitfalls to preserve

    Preserve exact file paths, symbol names, commands, and error messages. Omit raw tool output
    dumps and redundant chatter.
"};

const INCREMENTAL_COMPACTION_PROMPT: &str = indoc! {"
    You are updating an existing compaction summary with newly completed conversation turns.
    Merge the previous summary and the new turns into a single up-to-date structured handoff with
    these sections:
    - ## Goal: what the user is trying to accomplish
    - ## Progress: completed work, key decisions, and verified facts
    - ## Remaining: open tasks, blockers, and next steps
    - ## Constraints: explicit user requirements, conventions, or pitfalls to preserve

    Drop obsolete details, preserve exact file paths, symbol names, commands, and error messages,
    and omit raw tool output dumps.
"};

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

/// Resolves the compaction system prompt with precedence:
/// `<cwd>/.ox/prompts/compact.md` > `config.prompt_file` > `config.prompt` > built-in template.
pub fn resolve_compaction_prompt(
    cwd: &Path,
    config: &CompactionConfig,
    is_incremental: bool,
) -> Result<String, CompactionError> {
    let project_prompt = cwd.join(".ox/prompts/compact.md");
    if project_prompt.is_file() {
        return std::fs::read_to_string(&project_prompt).map_err(|source| {
            CompactionError::PromptFile {
                path: project_prompt,
                source,
            }
        });
    }

    if let Some(prompt_file) = &config.prompt_file {
        let resolved = if prompt_file.is_absolute() {
            prompt_file.clone()
        } else {
            cwd.join(prompt_file)
        };
        return std::fs::read_to_string(&resolved).map_err(|source| CompactionError::PromptFile {
            path: resolved,
            source,
        });
    }

    if let Some(prompt) = config.prompt.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(prompt.to_owned());
    }

    if is_incremental {
        Ok(INCREMENTAL_COMPACTION_PROMPT.to_owned())
    } else {
        Ok(DEFAULT_COMPACTION_PROMPT.to_owned())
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
        if let Some(section) = extract_tag_inner(prior, "<modified-files>", "</modified-files>") {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.modified.insert(line.to_owned());
            }
        }
        if let Some(section) = extract_tag_inner(prior, "<read-files>", "</read-files>") {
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
    let mut names = BTreeSet::new();

    if let Some(prior) = prior_summary
        && let Some(section) = extract_tag_inner(prior, "<active-skills>", "</active-skills>")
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

    let mut entries = String::new();
    let mut total_chars = 0usize;

    for name in names {
        let Some(skill) = skills.get(&name) else {
            continue;
        };
        if skill.activation == SkillActivation::Always {
            continue;
        }
        let Ok(body) = skills.load_body(&name) else {
            continue;
        };
        let entry = formatdoc! {"
            <skill name=\"{name}\">
            {body}
            </skill>
        "};
        let entry_chars = entry.chars().count();
        if total_chars.saturating_add(entry_chars) > MAX_PRESERVED_SKILLS_CHARS {
            let pointer = format!("<!-- omitted over budget: call load_skill(\"{name}\") -->");
            if !entries.is_empty() {
                entries.push('\n');
            }
            entries.push_str(&pointer);
            continue;
        }
        if !entries.is_empty() {
            entries.push('\n');
        }
        entries.push_str(entry.trim_end());
        total_chars = total_chars.saturating_add(entry_chars);
    }

    if entries.is_empty() {
        None
    } else {
        Some(formatdoc! {"
            <active-skills>
            {entries}
            </active-skills>"})
    }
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

    let system_prompt = resolve_compaction_prompt(req.cwd, req.config, is_incremental)?;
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
    let mut out = String::new();
    for msg in prefix {
        let role = match msg.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
        };
        let _ = writeln!(out, "[{role}]");
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    let _ = writeln!(out, "{text}");
                }

                ContentBlock::Reasoning { .. } | ContentBlock::RedactedReasoning { .. } => {}

                ContentBlock::ToolCall {
                    name, arguments, ..
                } => {
                    let _ = writeln!(out, "ToolCall({name}): {arguments}");
                }

                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let status = if *is_error { "error" } else { "ok" };
                    let _ = writeln!(out, "ToolResult({call_id}, {status}): {content}");
                }

                ContentBlock::Attachment {
                    media_type,
                    filename,
                    ..
                } => {
                    let label = filename.as_deref().unwrap_or("unnamed");
                    let _ = writeln!(out, "[Attachment: {label} ({media_type})]");
                }
            }
        }
        out.push('\n');
    }

    if let Some(guidance) = hook_guidance.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(out, "Additional compaction guidance:\n{guidance}\n");
    }
    if let Some(focus) = focus.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(out, "User focus instructions:\n{focus}");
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
        sections.push(formatdoc! {"
            <modified-files>
            {list}
            </modified-files>"});
    }

    if !files.read.is_empty() {
        let list = files.read.iter().cloned().collect::<Vec<_>>().join("\n");
        sections.push(formatdoc! {"
            <read-files>
            {list}
            </read-files>"});
    }

    if let Some(skills) = skills_block {
        sections.push(skills.to_owned());
    }

    let joined = sections.join("\n\n");
    formatdoc! {"
        {SUMMARY_OPEN_TAG}
        {joined}
        {SUMMARY_CLOSE_TAG}"}
}

fn extract_tag_inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)? + start;
    Some(text[start..end].trim())
}

fn extract_path_arg(arguments: &Value) -> Option<&str> {
    arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn collect_skill_tag_names(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    let marker = "<skill name=\"";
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
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use crate::message::AttachmentSource;

    use super::*;

    #[test]
    fn find_cut_point_snaps_to_user_turn_and_never_splits_tool_pairs() {
        let messages = vec![
            Message::user("first user turn"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "a.rs" }),
                    thought_signature: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    call_id: "c1".into(),
                    content: "x".repeat(400),
                    is_error: false,
                }],
            },
            Message::assistant("done reading"),
            Message::user("second user turn"),
            Message::assistant("ok"),
        ];

        // With keep_recent_tokens = 0, snaps to the last human user turn (index 4).
        assert_eq!(find_cut_point(&messages, 0), Some(4));

        // With keep_recent_tokens = 200, index 4 has < 200 tokens, index 2 is ToolResult (not a
        // user turn), and index 0 is excluded (`i > 0`), so no cut point exists.
        assert_eq!(find_cut_point(&messages, 200), None);
    }

    #[test]
    fn estimate_message_tokens_counts_chars_and_attachments() {
        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "a".repeat(40),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: Some("shot.png".into()),
                    source: AttachmentSource::Base64 {
                        data: "AAAA".into(),
                    },
                },
            ],
        };
        assert_eq!(
            estimate_message_tokens(&msg),
            10 + ATTACHMENT_TOKEN_ESTIMATE
        );
    }

    #[test]
    fn extract_files_tracks_modified_read_and_prior_summary() {
        let prior = indoc! {"
            ## Goal
            Ship compaction.

            <modified-files>
            src/old_mod.rs
            </modified-files>

            <read-files>
            src/old_read.rs
            src/promoted.rs
            </read-files>
        "};
        let prefix = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    id: "1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "src/fresh_read.rs" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "2".into(),
                    name: "edit".into(),
                    arguments: json!({ "path": "src/promoted.rs" }),
                    thought_signature: None,
                },
            ],
        }];

        let files = extract_files(&prefix, Some(prior));
        assert_eq!(
            files.modified,
            BTreeSet::from(["src/old_mod.rs".into(), "src/promoted.rs".into()])
        );
        assert_eq!(
            files.read,
            BTreeSet::from(["src/fresh_read.rs".into(), "src/old_read.rs".into()])
        );
    }

    #[test]
    fn extract_active_skills_skips_always_and_respects_budget() {
        let dir = tempdir().expect("create tempdir");
        let skills_dir = dir.path().join("skills");
        std::fs::create_dir_all(skills_dir.join("always-one")).unwrap();
        std::fs::create_dir_all(skills_dir.join("on-demand")).unwrap();
        std::fs::write(
            skills_dir.join("always-one/SKILL.md"),
            indoc! {"
                ---
                name: always-one
                description: Always active
                activation: always
                ---
                Always body.
            "},
        )
        .unwrap();
        std::fs::write(
            skills_dir.join("on-demand/SKILL.md"),
            indoc! {"
                ---
                name: on-demand
                description: Loaded on demand
                ---
                On-demand body.
            "},
        )
        .unwrap();

        let registry = SkillRegistry::discover(&[skills_dir]);
        let prefix = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "s1".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "always-one" }),
                    thought_signature: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    call_id: "s2".into(),
                    content: "<skill name=\"on-demand\">\nOn-demand body.\n</skill>".into(),
                    is_error: false,
                }],
            },
        ];

        let block = extract_active_skills_block(&prefix, None, &registry).expect("skills block");
        assert!(block.contains("<skill name=\"on-demand\">"));
        assert!(block.contains("On-demand body."));
        assert!(!block.contains("always-one"));
    }

    #[test]
    fn resolve_compaction_prompt_follows_precedence() {
        let dir = tempdir().expect("create tempdir");
        let custom_file = dir.path().join("custom.md");
        std::fs::write(&custom_file, "from prompt_file").unwrap();

        let default_cfg = CompactionConfig::default();
        assert_eq!(
            resolve_compaction_prompt(dir.path(), &default_cfg, false).unwrap(),
            DEFAULT_COMPACTION_PROMPT
        );
        assert_eq!(
            resolve_compaction_prompt(dir.path(), &default_cfg, true).unwrap(),
            INCREMENTAL_COMPACTION_PROMPT
        );

        let inline_cfg = CompactionConfig {
            prompt: Some("inline prompt".into()),
            ..CompactionConfig::default()
        };
        assert_eq!(
            resolve_compaction_prompt(dir.path(), &inline_cfg, false).unwrap(),
            "inline prompt"
        );

        let file_cfg = CompactionConfig {
            prompt: Some("inline prompt".into()),
            prompt_file: Some(custom_file),
            ..CompactionConfig::default()
        };
        assert_eq!(
            resolve_compaction_prompt(dir.path(), &file_cfg, false).unwrap(),
            "from prompt_file"
        );

        let project_prompt = dir.path().join(".ox/prompts/compact.md");
        std::fs::create_dir_all(project_prompt.parent().unwrap()).unwrap();
        std::fs::write(&project_prompt, "from project").unwrap();
        assert_eq!(
            resolve_compaction_prompt(dir.path(), &file_cfg, false).unwrap(),
            "from project"
        );
    }

    #[test]
    fn extract_active_skills_emits_pointer_over_budget_and_preserves_prior_skills() {
        let dir = tempdir().expect("create tempdir");
        let skills_dir = dir.path().join("skills");
        std::fs::create_dir_all(skills_dir.join("alpha-small")).unwrap();
        std::fs::create_dir_all(skills_dir.join("beta-huge")).unwrap();
        std::fs::write(
            skills_dir.join("alpha-small/SKILL.md"),
            indoc! {"
                ---
                name: alpha-small
                description: Small prior skill
                ---
                Small body.
            "},
        )
        .unwrap();
        let huge_body = "x".repeat(MAX_PRESERVED_SKILLS_CHARS + 64);
        std::fs::write(
            skills_dir.join("beta-huge/SKILL.md"),
            formatdoc! {"
                ---
                name: beta-huge
                description: Oversized skill
                ---
                {huge_body}
            "},
        )
        .unwrap();

        let registry = SkillRegistry::discover(&[skills_dir]);
        let prior = indoc! {"
            ## Goal
            Continue work.

            <active-skills>
            <skill name=\"alpha-small\">
            Small body.
            </skill>
            </active-skills>
        "};
        let prefix = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "s1".into(),
                name: "load_skill".into(),
                arguments: json!({ "name": "beta-huge" }),
                thought_signature: None,
            }],
        }];

        let block =
            extract_active_skills_block(&prefix, Some(prior), &registry).expect("skills block");
        assert!(block.contains("<skill name=\"alpha-small\">"));
        assert!(block.contains("Small body."));
        assert!(block.contains("load_skill(\"beta-huge\")"));
        assert!(!block.contains(&huge_body));
    }

    #[tokio::test]
    async fn compact_messages_returns_nothing_to_compact_on_single_turn() {
        use crate::test_support::ScriptedWire;

        let dir = tempdir().expect("create tempdir");
        let wire = ScriptedWire::new(Vec::new());
        let cfg = CompactionConfig {
            keep_recent_tokens: 0,
            ..CompactionConfig::default()
        };
        let skills = SkillRegistry::new();
        let req = CompactRequest {
            wire: &wire,
            model: "mock-model",
            cwd: dir.path(),
            config: &cfg,
            skills: &skills,
            plugins: None,
            trigger: CompactionTrigger::Manual,
            focus: None,
            hook_guidance: None,
        };

        let err = compact_messages(&req, &[Message::user("only one")]).await;
        assert!(matches!(err, Err(CompactionError::NothingToCompact)));
    }

    #[tokio::test]
    async fn incremental_compaction_preserves_prior_files_and_active_skills() {
        use crate::client::StopReason;
        use crate::test_support::ScriptedWire;

        let dir = tempdir().expect("create tempdir");
        let skills_dir = dir.path().join("skills");
        std::fs::create_dir_all(skills_dir.join("rust-style")).unwrap();
        std::fs::write(
            skills_dir.join("rust-style/SKILL.md"),
            indoc! {"
                ---
                name: rust-style
                description: Rust style guide
                ---
                Use indoc for multiline strings.
            "},
        )
        .unwrap();
        let skills = SkillRegistry::discover(&[skills_dir]);

        let wire = ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("## Goal\nMerged summary".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]);

        let cfg = CompactionConfig {
            keep_recent_tokens: 0,
            ..CompactionConfig::default()
        };
        let req = CompactRequest {
            wire: &wire,
            model: "mock-model",
            cwd: dir.path(),
            config: &cfg,
            skills: &skills,
            plugins: None,
            trigger: CompactionTrigger::Auto,
            focus: None,
            hook_guidance: None,
        };

        let prior_msg = Message::user(indoc! {"
            <compaction-summary>
            ## Goal
            Initial summary

            <modified-files>
            src/lib.rs
            </modified-files>

            <active-skills>
            <skill name=\"rust-style\">
            Use indoc for multiline strings.
            </skill>
            </active-skills>
            </compaction-summary>
        "});
        let messages = vec![
            prior_msg,
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "src/main.rs" }),
                    thought_signature: None,
                }],
            },
            Message::user("latest user turn"),
        ];

        let (next, outcome) = compact_messages(&req, &messages)
            .await
            .expect("incremental compaction");
        assert_eq!(next.len(), 2);
        assert_eq!(outcome.before_messages, 3);
        assert_eq!(outcome.after_messages, 2);
        assert!(outcome.summary.contains("Merged summary"));
        assert!(outcome.summary.contains("src/lib.rs"));
        assert!(outcome.summary.contains("src/main.rs"));
        assert!(outcome.summary.contains("<skill name=\"rust-style\">"));
        assert!(outcome.summary.contains("Use indoc for multiline strings."));
    }
}
