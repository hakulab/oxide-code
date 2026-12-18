//! Cache-safe session recap prompt construction and session-age helpers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indoc::indoc;
use ox_core::message::{ContentBlock, Message, Role};
use ox_protocol::plugin::HostCompleteParams;

use crate::style::config::TuiRecapConfig;

pub(super) const RECAP_NOTICE_KEY: &str = "recap.loading";

const MAX_RECAP_MESSAGES: usize = 24;
const MAX_RECAP_PROMPT_CHARS: usize = 16_000;
const MAX_RECAP_BLOCK_CHARS: usize = 1_500;
const RECAP_MAX_TOKENS: u32 = 512;

const RECAP_SYSTEM_PROMPT: &str = indoc! {"
    You are generating a brief, read-only session recap for a developer returning to an active \
    coding session.
    Summarize concisely in Markdown using short bullet points:
    - Current goal and progress so far
    - Key files, decisions, or findings
    - Open questions or next steps
    Keep the recap scannable and under 12 lines. Do not invent details not present in the \
    transcript."
};

pub(super) fn build_recap_params(
    messages: &[Message],
    session_id: Option<&str>,
    config: &TuiRecapConfig,
) -> HostCompleteParams {
    HostCompleteParams {
        prompt: format_recap_transcript(messages),
        system: Some(RECAP_SYSTEM_PROMPT.to_owned()),
        profile: config.profile.clone(),
        model: config.model.clone(),
        reasoning_effort: None,
        max_tokens: Some(RECAP_MAX_TOKENS),
        session_id: session_id.map(ToOwned::to_owned),
    }
}

pub(super) fn is_session_older_than(updated_at_ms: i64, now_ms: i64, threshold: Duration) -> bool {
    let threshold_ms = i64::try_from(threshold.as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_sub(updated_at_ms) >= threshold_ms
}

pub(super) fn current_unix_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

fn format_recap_transcript(messages: &[Message]) -> String {
    let start = messages.len().saturating_sub(MAX_RECAP_MESSAGES);
    let mut sections = Vec::new();
    let mut total_chars = 0usize;

    for message in messages[start..].iter().rev() {
        let Some(formatted) = format_message_for_recap(message) else {
            continue;
        };
        let len = formatted.chars().count();
        if !sections.is_empty() && total_chars + len > MAX_RECAP_PROMPT_CHARS {
            break;
        }
        total_chars += len;
        sections.push(formatted);
    }

    sections.reverse();
    let mut out = String::from("Summarize the following recent session transcript:\n\n");
    out.push_str(&sections.join("\n\n"));
    out
}

fn format_message_for_recap(message: &Message) -> Option<String> {
    let role = match message.role {
        Role::User => "User",
        Role::Assistant => "Assistant",
    };
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(truncate_chars(trimmed, MAX_RECAP_BLOCK_CHARS));
                }
            }
            ContentBlock::ToolCall { name, .. } => {
                parts.push(format!("[tool call: {name}]"));
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let tag = if *is_error {
                    "tool error"
                } else {
                    "tool result"
                };
                let trimmed = content.trim();
                if trimmed.is_empty() {
                    parts.push(format!("[{tag}]"));
                } else {
                    parts.push(format!(
                        "[{tag}: {}]",
                        truncate_chars(trimmed, MAX_RECAP_BLOCK_CHARS / 2)
                    ));
                }
            }
            ContentBlock::Reasoning { .. } | ContentBlock::RedactedReasoning { .. } => {}
            ContentBlock::Attachment { media_type, .. } => {
                parts.push(format!("[attachment: {media_type}]"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("{role}:\n{}", parts.join("\n")))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.char_indices();
    if let Some((byte_idx, _)) = iter.nth(max_chars) {
        let mut truncated = text[..byte_idx].to_owned();
        truncated.push_str("...");
        truncated
    } else {
        text.to_owned()
    }
}
