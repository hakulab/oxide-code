//! Strict 4-state JSON verdict parser and prompt templates for goal loops and completeness gates.

use std::fmt::Write as _;

use anyhow::{Result, bail};
use indoc::{formatdoc, indoc};
use ox_protocol::plugin::{WireContentBlock, WireMessage, WireRole};
use serde::de::{Deserializer, Error as _};
use serde::{Deserialize, Serialize};

use crate::state::GoalState;

const MAX_RECENT_MESSAGES_CHARS: usize = 8_000;
const MAX_SINGLE_MESSAGE_CHARS: usize = 2_000;

/// Built-in system prompt for multi-round goal loop verification.
pub const GOAL_VERIFIER_SYSTEM_PROMPT: &str = indoc! {r#"
    You are a strict, objective goal-loop verifier evaluating whether an autonomous coding agent has satisfied its assigned objective.

    Return ONLY a single JSON object with no surrounding prose:
    {
      "verdict": "completed" | "continue" | "blocked" | "impossible",
      "reason": "concise factual explanation",
      "next_step": "concrete next action when verdict is continue (omit or null otherwise)"
    }

    Verdict meanings:
    - "completed": Every requirement of the objective is verified done.
    - "continue": Actionable work remains; provide a specific, self-contained `next_step` telling the agent what to do next.
    - "blocked": Progress requires human input, missing credentials, external approval, or an unresolvable environment blocker.
    - "impossible": The objective is contradictory, infeasible, or cannot be achieved in this workspace.
"#};

/// Built-in system prompt for the single-turn completeness gate on `Stop`.
pub const COMPLETENESS_GATE_SYSTEM_PROMPT: &str = indoc! {r#"
    You are a strict completeness verifier checking whether an AI coding assistant fully satisfied the user's latest request before stopping.

    Return ONLY a single JSON object with no surrounding prose:
    {
      "verdict": "completed" | "continue" | "blocked" | "impossible",
      "reason": "concise factual explanation",
      "next_step": "concrete missing step to finish when verdict is continue (omit or null otherwise)"
    }

    Verdict meanings:
    - "completed": The assistant answered or completed the user's request, or legitimately asked a clarifying question when the request was ambiguous.
    - "continue": The assistant stopped prematurely with concrete unfulfilled parts of the user's request; provide a specific `next_step`.
    - "blocked": Completion requires human action, credentials, or external access outside the assistant's control.
    - "impossible": The user's request cannot be fulfilled as stated.
"#};

/// Four-state verdict returned by `host/complete` verifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictKind {
    /// Objective or request is completely satisfied.
    Completed,
    /// Actionable work remains; block `Stop` and instruct the agent with `next_step`.
    Continue,
    /// External blocker requires human intervention; terminate loop immediately.
    Blocked,
    /// Objective is infeasible or contradictory; terminate loop immediately.
    Impossible,
}

/// Structured verdict parsed from a `host/complete` verifier response.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GoalVerdict {
    /// Four-state verdict classification.
    #[serde(deserialize_with = "deserialize_verdict_kind")]
    pub verdict: VerdictKind,
    /// Short factual rationale for the verdict.
    #[serde(default)]
    pub reason: String,
    /// Actionable follow-up instruction when [`Self::verdict`] is [`VerdictKind::Continue`].
    pub next_step: Option<String>,
}

impl GoalVerdict {
    /// Returns a trimmed, non-empty reason string, falling back to a default description.
    pub fn effective_reason(&self) -> String {
        let trimmed = self.reason.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        match self.verdict {
            VerdictKind::Completed => "Goal objective completed.".to_owned(),
            VerdictKind::Continue => "Additional work is required to reach the goal.".to_owned(),
            VerdictKind::Blocked => "Goal is blocked and requires human intervention.".to_owned(),
            VerdictKind::Impossible => "Goal was judged impossible to complete.".to_owned(),
        }
    }

    /// Returns the continuation prompt for `PluginHookResult.reason` when continuing.
    pub fn effective_next_step(&self) -> String {
        if let Some(step) = self
            .next_step
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return step.to_owned();
        }
        self.effective_reason()
    }
}

fn deserialize_verdict_kind<'de, D>(deserializer: D) -> std::result::Result<VerdictKind, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" => Ok(VerdictKind::Completed),
        "continue" => Ok(VerdictKind::Continue),
        "blocked" => Ok(VerdictKind::Blocked),
        "impossible" => Ok(VerdictKind::Impossible),
        other => Err(D::Error::unknown_variant(
            other,
            &["completed", "continue", "blocked", "impossible"],
        )),
    }
}

/// Parses a [`GoalVerdict`] from raw JSON, markdown-fenced JSON, or prose containing a JSON object.
pub fn parse_verdict(raw: &str) -> Result<GoalVerdict> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        bail!("verifier returned an empty response");
    }

    let cleaned = strip_thinking_blocks(trimmed);
    let candidate = cleaned.trim();
    if candidate.is_empty() {
        bail!("verifier returned only thinking tags without a JSON verdict");
    }

    if let Ok(verdict) = serde_json::from_str::<GoalVerdict>(candidate) {
        return Ok(normalize_verdict(verdict));
    }

    for block in extract_fenced_blocks(candidate).into_iter().rev() {
        if let Ok(verdict) = serde_json::from_str::<GoalVerdict>(block.trim()) {
            return Ok(normalize_verdict(verdict));
        }
        for obj in extract_top_level_objects(block).into_iter().rev() {
            if let Ok(verdict) = serde_json::from_str::<GoalVerdict>(obj) {
                return Ok(normalize_verdict(verdict));
            }
        }
    }

    for obj in extract_top_level_objects(candidate).into_iter().rev() {
        if let Ok(verdict) = serde_json::from_str::<GoalVerdict>(obj) {
            return Ok(normalize_verdict(verdict));
        }
    }

    bail!("verifier response did not contain a valid goal verdict JSON object");
}

fn normalize_verdict(mut verdict: GoalVerdict) -> GoalVerdict {
    verdict.reason = verdict.reason.trim().to_owned();
    verdict.next_step = verdict
        .next_step
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    verdict
}

/// Formats the user prompt sent to `host/complete` for multi-round goal verification.
pub fn build_goal_verifier_prompt(
    state: &GoalState,
    elapsed_secs: u64,
    last_assistant_message: Option<&str>,
    recent_messages: &[WireMessage],
    custom_template: Option<&str>,
) -> String {
    let notes = if state.progress_notes.is_empty() {
        "(none)".to_owned()
    } else {
        state
            .progress_notes
            .iter()
            .map(|note| format!("- {note}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let last_msg = last_assistant_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(no assistant message)");
    let transcript = format_recent_messages(recent_messages);
    let cost_line = match state.max_cost_usd {
        Some(cap) => format!("${:.4} / ${cap:.4}", state.cumulative_cost_usd),
        None => format!("${:.4} (no cap)", state.cumulative_cost_usd),
    };
    let objective = &state.objective;
    let next_round = state.rounds_started.saturating_add(1);
    let max_rounds = state.max_rounds;
    let max_duration_secs = state.max_duration_secs;

    let mut prompt = formatdoc! {"
        <goal>
        Objective: {objective}
        Round: {next_round} / {max_rounds}
        Elapsed: {elapsed_secs}s / {max_duration_secs}s
        Cumulative cost: {cost_line}
        </goal>

        <progress_notes>
        {notes}
        </progress_notes>

        <recent_messages>
        {transcript}
        </recent_messages>

        <last_assistant_message>
        {last_msg}
        </last_assistant_message>
    "};

    if let Some(extra) = custom_template.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push('\n');
        prompt.push_str(extra);
        prompt.push('\n');
    }

    prompt
}

/// Formats the user prompt sent to `host/complete` for the single-turn completeness gate.
pub fn build_completeness_gate_prompt(
    user_prompt: Option<&str>,
    last_assistant_message: Option<&str>,
    recent_messages: &[WireMessage],
    custom_template: Option<&str>,
) -> String {
    let request = user_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(no user prompt captured)");
    let last_msg = last_assistant_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(no assistant message)");
    let transcript = format_recent_messages(recent_messages);

    let mut prompt = formatdoc! {"
        <user_request>
        {request}
        </user_request>

        <recent_messages>
        {transcript}
        </recent_messages>

        <last_assistant_message>
        {last_msg}
        </last_assistant_message>
    "};

    if let Some(extra) = custom_template.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push('\n');
        prompt.push_str(extra);
        prompt.push('\n');
    }

    prompt
}

fn format_recent_messages(messages: &[WireMessage]) -> String {
    if messages.is_empty() {
        return "(none)".to_owned();
    }

    let mut out = String::new();
    for msg in messages {
        let role = match msg.role {
            WireRole::User => "user",
            WireRole::Assistant => "assistant",
        };
        let mut body = String::new();
        for block in &msg.content {
            match block {
                WireContentBlock::Text { text } => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(text.trim());
                }
                WireContentBlock::ToolCall { name, .. } => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    _ = write!(body, "[tool_call: {name}]");
                }
                WireContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    let tag = if *is_error {
                        "tool_error"
                    } else {
                        "tool_result"
                    };
                    let snippet = truncate_chars(content.trim(), 400);
                    _ = write!(body, "[{tag}: {snippet}]");
                }
                WireContentBlock::Attachment { media_type, .. } => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    _ = write!(body, "[attachment: {media_type}]");
                }
                WireContentBlock::Reasoning { .. } | WireContentBlock::RedactedReasoning { .. } => {
                }
            }
        }
        if body.is_empty() {
            continue;
        }
        let clipped = truncate_chars(&body, MAX_SINGLE_MESSAGE_CHARS);
        let entry = format!("[{role}]\n{clipped}\n\n");
        if out.len().saturating_add(entry.len()) > MAX_RECENT_MESSAGES_CHARS {
            out.push_str("[truncated]\n");
            break;
        }
        out.push_str(&entry);
    }

    let trimmed = out.trim();
    if trimmed.is_empty() {
        "(none)".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn strip_thinking_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some((open_idx, open_len, close_tag)) = find_next_thinking_open(rest) {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + open_len..];
        if let Some(close_idx) = find_ascii_case_insensitive(after_open, close_tag) {
            rest = &after_open[close_idx + close_tag.len()..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn find_next_thinking_open(text: &str) -> Option<(usize, usize, &'static str)> {
    const TAGS: [(&str, &str); 2] = [("<thinking>", "</thinking>"), ("<think>", "</think>")];
    TAGS.into_iter()
        .filter_map(|(open, close)| {
            find_ascii_case_insensitive(text, open).map(|idx| (idx, open.len(), close))
        })
        .min_by_key(|(idx, _, _)| *idx)
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let needle_bytes = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .position(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn extract_fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut offset = 0usize;

    while let Some((rel, fence_char)) = find_next_fence(&text[offset..]) {
        let fence_start = offset + rel;
        let after_start = &text[fence_start..];
        let open_len = after_start.chars().take_while(|&c| c == fence_char).count();
        let body_start = fence_start + open_len;
        let after_open = &text[body_start..];

        let (content_start, next_offset) = match after_open.find('\n') {
            Some(nl) => {
                let inner = &after_open[nl + 1..];
                if let Some((close_start, close_end)) =
                    find_closing_fence_line(inner, fence_char, open_len)
                {
                    let body = &inner[..close_start];
                    if !body.trim().is_empty() {
                        blocks.push(body);
                    }
                    offset = body_start + nl + 1 + close_end;
                    continue;
                }
                (body_start + nl + 1, text.len())
            }
            None => (body_start, text.len()),
        };

        let body = &text[content_start..];
        if !body.trim().is_empty() {
            blocks.push(body);
        }
        offset = next_offset;
    }

    blocks
}

fn find_next_fence(text: &str) -> Option<(usize, char)> {
    match (text.find("```"), text.find("~~~")) {
        (Some(a), Some(b)) if a <= b => Some((a, '`')),
        (_, Some(b)) => Some((b, '~')),
        (Some(a), None) => Some((a, '`')),
        (None, None) => None,
    }
}

fn find_closing_fence_line(
    inner: &str,
    fence_char: char,
    open_len: usize,
) -> Option<(usize, usize)> {
    let mut line_start = 0usize;
    while line_start < inner.len() {
        let rest = &inner[line_start..];
        let (line, line_end) = match rest.find('\n') {
            Some(rel_nl) => (&rest[..rel_nl], line_start + rel_nl + 1),
            None => (rest, inner.len()),
        };
        let trimmed = line.trim();
        if trimmed.len() >= open_len && trimmed.chars().all(|c| c == fence_char) {
            return Some((line_start, line_end));
        }
        line_start = line_end;
    }
    None
}

fn extract_top_level_objects(text: &str) -> Vec<&str> {
    let mut candidates = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' if depth > 0 => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                if depth == 0 {
                    continue;
                }
                depth -= 1;
                if depth == 0
                    && let Some(obj_start) = start.take()
                {
                    candidates.push(&text[obj_start..=idx]);
                }
            }
            _ => {}
        }
    }

    candidates
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::{GoalVerdict, VerdictKind, parse_verdict};

    #[test]
    fn parses_all_four_verdict_states() {
        let cases = [
            (
                r#"{"verdict": "completed", "reason": "All checks pass."}"#,
                GoalVerdict {
                    verdict: VerdictKind::Completed,
                    reason: "All checks pass.".to_owned(),
                    next_step: None,
                },
            ),
            (
                r#"{"verdict": "continue", "reason": "One test failed.", "next_step": "Fix parser test."}"#,
                GoalVerdict {
                    verdict: VerdictKind::Continue,
                    reason: "One test failed.".to_owned(),
                    next_step: Some("Fix parser test.".to_owned()),
                },
            ),
            (
                r#"{"verdict": "BLOCKED", "reason": "Missing API credentials."}"#,
                GoalVerdict {
                    verdict: VerdictKind::Blocked,
                    reason: "Missing API credentials.".to_owned(),
                    next_step: None,
                },
            ),
            (
                r#"{"verdict": "impossible", "reason": "Target platform unsupported."}"#,
                GoalVerdict {
                    verdict: VerdictKind::Impossible,
                    reason: "Target platform unsupported.".to_owned(),
                    next_step: None,
                },
            ),
        ];

        for (raw, expected) in cases {
            assert_eq!(parse_verdict(raw).expect("parse verdict"), expected);
        }
    }

    #[test]
    fn parses_fenced_and_thinking_wrapped_verdicts() {
        let fenced = indoc! {r#"
            <think>Evaluating test output...</think>
            Here is the verdict:
            ```json
            {"verdict": "continue", "reason": "Clippy still warns.", "next_step": "Run cargo clippy and fix warnings."}
            ```
        "#};
        let parsed = parse_verdict(fenced).expect("parse fenced");
        assert_eq!(parsed.verdict, VerdictKind::Continue);
        assert_eq!(
            parsed.effective_next_step(),
            "Run cargo clippy and fix warnings."
        );

        let tilde = indoc! {r#"
            ~~~json
            {"verdict": "completed", "reason": "Done."}
            ~~~
        "#};
        assert_eq!(
            parse_verdict(tilde).expect("parse tilde").verdict,
            VerdictKind::Completed
        );
    }

    #[test]
    fn rejects_empty_and_malformed_verdicts() {
        for raw in [
            "",
            "   ",
            "<think>only reasoning</think>",
            "Looks good to me!",
            r#"{"verdict": "unknown", "reason": "bad"}"#,
            r#"{"reason": "missing verdict"}"#,
            r#"{"verdict": 123}"#,
        ] {
            assert!(parse_verdict(raw).is_err(), "expected error for `{raw}`");
        }
    }
}
