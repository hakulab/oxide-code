//! Structured JSON verdict parsing and redacted failure diagnostics for guard hook model responses.

use std::sync::LazyLock;

use anyhow::{Error, Result, anyhow};
use ox_protocol::display::sanitize_single_line_checked;
use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision, PluginHookResult};
use regex::Regex;
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};

const REDACT_PREFIX_BYTES: usize = 4_096;
const DIAGNOSTIC_PREVIEW_CHARS: usize = 160;
const STOP_REASON_MAX_CHARS: usize = 64;
const REDACTED: &str = "[REDACTED]";

// ANSI CSI, OSC (including unclosed trailing sequences), and two-byte ESC sequences.
static ANSI_ESCAPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\x1b\[|\x{009b})[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\|$)|\x1b[@-Z\\-_]",
    )
    .expect("valid ANSI escape regex")
});

// PEM private key blocks, including truncated blocks extending to end of input.
static PEM_PRIVATE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
    )
    .expect("valid PEM private key regex")
});

// HTTP Authorization headers and standalone Bearer or Basic credentials.
static AUTH_CREDENTIAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(authorization["']?\s*[:=]\s*["']?(?:(?:bearer|basic|token)\s+)?|\bbearer\s+)[^\s"',;}\]]+|(?i)(\bbasic\s+)[A-Za-z0-9+/=_-]{12,}"#,
    )
    .expect("valid auth credential regex")
});

// Embedded credentials in URLs (`scheme://user:pass@host`).
static URL_CREDENTIAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^\s/@:]+:[^\s/@]+@")
        .expect("valid URL credential regex")
});

// Known API key prefixes and JWTs, including truncated tails.
static KNOWN_SECRET_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        // cspell:disable-next-line
        r"\b(?:sk[-_][A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9_]{8,}|github_pat_[A-Za-z0-9_]{8,}|glpat-[A-Za-z0-9_-]{8,}|(?:AKIA|ASIA)[0-9A-Z]{12,}|AIza[0-9A-Za-z_-]{12,}|xox[baprs]-[A-Za-z0-9-]{8,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_.-]*)",
    )
    .expect("valid known secret prefix regex")
});

// Key-value secret assignments, including truncated quoted values extending to end of input.
static KV_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(["']?(?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|id[_-]?token|client[_-]?secret|secret[_-]?key|private[_-]?key|password|passwd|pwd|secret|credential|x-api-key|(?:[A-Za-z0-9_-]*[_-])?token)\b["']?\s*[:=]\s*)(?:(?:"(?:\\.|[^"\\])*(?:"|$))|(?:'(?:\\.|[^'\\])*(?:'|$))|[^\s,;}\]]+)"#,
    )
    .expect("valid key-value secret regex")
});

/// Three-way permission verdict returned by a `PermissionRequest` guard evaluator.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PermissionVerdict {
    /// Permission decision as a [`PermissionDecision`] value, trimmed and matched case-insensitively during deserialization.
    #[serde(deserialize_with = "deserialize_permission_decision")]
    pub decision: PermissionDecision,
    /// Optional human-readable explanation for [`Self::decision`].
    pub reason: Option<String>,
}

impl PermissionVerdict {
    /// Converts this verdict into a [`PluginHookResult`] for `hook/invoke`.
    pub fn into_hook_result(self) -> PluginHookResult {
        PluginHookResult {
            block: false,
            reason: None,
            system_message: None,
            hook_specific_output: Some(HookSpecificOutput {
                permission_decision: Some(self.decision),
                permission_decision_reason: trim_non_empty(self.reason),
                ..HookSpecificOutput::default()
            }),
        }
    }
}

/// Structured JSON verdict returned by a prompt or agent guard evaluator.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardVerdict {
    /// Whether the guard check passed (`true`) or blocked (`false`).
    pub ok: bool,
    /// Optional human-readable explanation when [`Self::ok`] is `false`.
    pub reason: Option<String>,
    /// Optional system message injected when [`Self::ok`] is `true`.
    pub system_message: Option<String>,
    /// Optional additional context injected when [`Self::ok`] is `true`.
    pub additional_context: Option<String>,
}

impl GuardVerdict {
    /// Converts this verdict into a [`PluginHookResult`] for `hook/invoke`.
    pub fn into_hook_result(self) -> PluginHookResult {
        if !self.ok {
            let reason =
                trim_non_empty(self.reason).unwrap_or_else(|| "blocked by guard rule".to_owned());
            return PluginHookResult {
                block: true,
                reason: Some(reason),
                system_message: None,
                hook_specific_output: None,
            };
        }

        let hook_specific_output =
            trim_non_empty(self.additional_context).map(|ctx| HookSpecificOutput {
                additional_context: Some(ctx),
                ..HookSpecificOutput::default()
            });

        PluginHookResult {
            block: false,
            reason: None,
            system_message: trim_non_empty(self.system_message),
            hook_specific_output,
        }
    }
}

/// Parses a [`GuardVerdict`] from raw JSON, a fenced Markdown code block, or an inline JSON object.
pub fn parse_verdict(raw: &str, stop_reason: Option<&str>) -> Result<GuardVerdict> {
    let label = "guard response";
    let trimmed = strip_bom_and_trim(raw);
    if trimmed.is_empty() {
        return Err(format_empty_failure(label, stop_reason));
    }

    if let Some(verdict) = try_parse_candidate::<GuardVerdict>(trimmed) {
        return Ok(verdict);
    }

    let (cleaned, stripped_thinking) = strip_thinking_blocks(trimmed);
    let cleaned = cleaned.trim();
    if cleaned.is_empty() && stripped_thinking {
        return Err(format_thinking_only_failure(label, raw, stop_reason));
    }

    if let Some(verdict) = try_extract_payload::<GuardVerdict>(cleaned) {
        return Ok(verdict);
    }

    Err(format_parse_failure(label, raw, cleaned, stop_reason))
}

/// Parses a `PermissionRequest` verdict into a [`PluginHookResult`].
///
/// Accepts a [`PermissionVerdict`] (see [`PermissionDecision`] for valid values) or a
/// backward-compatible [`GuardVerdict`] (`{"ok": false, ...}` mapped to [`PermissionDecision::Deny`],
/// and `{"ok": true, ...}` passing through with optional messages).
pub fn parse_permission_verdict(raw: &str, stop_reason: Option<&str>) -> Result<PluginHookResult> {
    let label = "permission classifier response";
    let trimmed = strip_bom_and_trim(raw);
    if trimmed.is_empty() {
        return Err(format_empty_failure(label, stop_reason));
    }

    if let Some(verdict) = try_parse_candidate::<PermissionVerdict>(trimmed) {
        return Ok(verdict.into_hook_result());
    }
    if let Some(legacy) = try_parse_candidate::<GuardVerdict>(trimmed) {
        return Ok(legacy_permission_result(legacy));
    }

    let (cleaned, stripped_thinking) = strip_thinking_blocks(trimmed);
    let cleaned = cleaned.trim();
    if cleaned.is_empty() && stripped_thinking {
        return Err(format_thinking_only_failure(label, raw, stop_reason));
    }

    if let Some(verdict) = try_extract_payload::<PermissionVerdict>(cleaned) {
        return Ok(verdict.into_hook_result());
    }
    if let Some(legacy) = try_extract_payload::<GuardVerdict>(cleaned) {
        return Ok(legacy_permission_result(legacy));
    }

    Err(format_parse_failure(label, raw, cleaned, stop_reason))
}

fn deserialize_permission_decision<'de, D>(
    deserializer: D,
) -> std::result::Result<PermissionDecision, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("allow") {
        Ok(PermissionDecision::Allow)
    } else if trimmed.eq_ignore_ascii_case("deny") {
        Ok(PermissionDecision::Deny)
    } else if trimmed.eq_ignore_ascii_case("ask") {
        Ok(PermissionDecision::Ask)
    } else {
        Err(D::Error::unknown_variant(
            trimmed,
            &["allow", "deny", "ask"],
        ))
    }
}

fn legacy_permission_result(legacy: GuardVerdict) -> PluginHookResult {
    if !legacy.ok {
        return PermissionVerdict {
            decision: PermissionDecision::Deny,
            reason: Some(
                trim_non_empty(legacy.reason).unwrap_or_else(|| "blocked by guard rule".to_owned()),
            ),
        }
        .into_hook_result();
    }
    legacy.into_hook_result()
}

fn strip_bom_and_trim(raw: &str) -> &str {
    raw.trim().trim_start_matches('\u{feff}').trim()
}

fn strip_thinking_blocks(input: &str) -> (String, bool) {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    let mut stripped = false;

    while pos < input.len() {
        let rest_lower = &lower[pos..];
        let next_tag = match (rest_lower.find("<think>"), rest_lower.find("<thinking>")) {
            (Some(a), Some(b)) if a <= b => Some((a, "<think>", "</think>")),
            (_, Some(b)) => Some((b, "<thinking>", "</thinking>")),
            (Some(a), None) => Some((a, "<think>", "</think>")),
            (None, None) => None,
        };

        let Some((rel_start, open_tag, close_tag)) = next_tag else {
            out.push_str(&input[pos..]);
            break;
        };

        let abs_start = pos + rel_start;
        let after_open = abs_start + open_tag.len();

        if let Some(rel_end) = lower[after_open..].find(close_tag) {
            out.push_str(&input[pos..abs_start]);
            pos = after_open + rel_end + close_tag.len();
            stripped = true;
        } else if out.trim().is_empty() && input[pos..abs_start].trim().is_empty() {
            stripped = true;
            break;
        } else {
            out.push_str(&input[pos..after_open]);
            pos = after_open;
        }
    }

    (out, stripped)
}

fn try_extract_payload<T: DeserializeOwned>(cleaned: &str) -> Option<T> {
    if let Some(value) = try_parse_candidate::<T>(cleaned) {
        return Some(value);
    }

    for block in extract_fenced_blocks(cleaned).into_iter().rev() {
        if let Some(value) = try_parse_candidate::<T>(block) {
            return Some(value);
        }
        for candidate in extract_top_level_objects(block).into_iter().rev() {
            if let Some(value) = try_parse_candidate::<T>(candidate) {
                return Some(value);
            }
        }
    }

    for candidate in extract_top_level_objects(cleaned).into_iter().rev() {
        if let Some(value) = try_parse_candidate::<T>(candidate) {
            return Some(value);
        }
    }

    None
}

fn try_parse_candidate<T: DeserializeOwned>(slice: &str) -> Option<T> {
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<T>(trimmed) {
        return Some(value);
    }
    let normalized = normalize_json_candidate(trimmed)?;
    serde_json::from_str::<T>(&normalized).ok()
}

fn normalize_json_candidate(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    let mut changed = false;

    while let Some(ch) = chars.next() {
        if in_string {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            match ch {
                '\\' => {
                    out.push(ch);
                    escaped = true;
                }
                '"' => {
                    out.push(ch);
                    in_string = false;
                }
                '\n' => {
                    out.push_str("\\n");
                    changed = true;
                }
                '\r' => {
                    out.push_str("\\r");
                    changed = true;
                }
                '\t' => {
                    out.push_str("\\t");
                    changed = true;
                }
                _ => out.push(ch),
            }
            continue;
        }

        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            ',' => {
                let next_non_ws = chars.clone().find(|c| !c.is_whitespace());
                if matches!(next_non_ws, Some('}' | ']')) {
                    changed = true;
                } else {
                    out.push(ch);
                }
            }
            _ => out.push(ch),
        }
    }

    if in_string || !changed {
        return None;
    }
    Some(out)
}

fn extract_fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = text;

    while let Some((open, marker, fence_char)) = find_next_fence(rest) {
        let mut after_open = &rest[open + marker.len()..];
        after_open = after_open.trim_start_matches(fence_char);

        let (raw_body, next_rest) = if let Some(close) = after_open.find(marker) {
            let after_close = after_open[close + marker.len()..].trim_start_matches(fence_char);
            (&after_open[..close], after_close)
        } else {
            (after_open, "")
        };

        let body = strip_fence_info_string(raw_body);
        if !body.is_empty() {
            blocks.push(body);
        }
        rest = next_rest;
    }

    blocks
}

fn find_next_fence(text: &str) -> Option<(usize, &'static str, char)> {
    match (text.find("```"), text.find("~~~")) {
        (Some(a), Some(b)) if a <= b => Some((a, "```", '`')),
        (_, Some(b)) => Some((b, "~~~", '~')),
        (Some(a), None) => Some((a, "```", '`')),
        (None, None) => None,
    }
}

fn strip_fence_info_string(raw_body: &str) -> &str {
    if let Some(newline) = raw_body.find('\n') {
        let first_line = raw_body[..newline].trim();
        if !first_line.contains('{') {
            return raw_body[newline + 1..].trim();
        }
    }

    let trimmed = raw_body.trim();
    if let Some(ws_idx) = trimmed.find(char::is_whitespace) {
        let head = &trimmed[..ws_idx];
        if !head.is_empty()
            && head
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return trimmed[ws_idx..].trim();
        }
    }
    trimmed
}

fn extract_top_level_objects(text: &str) -> Vec<&str> {
    let mut open_braces: Vec<usize> = Vec::new();
    let mut candidates: Vec<(usize, usize)> = Vec::new();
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
            '"' if !open_braces.is_empty() => {
                in_string = true;
            }
            '{' => {
                open_braces.push(idx);
            }
            '}' => {
                if let Some(start) = open_braces.pop() {
                    while candidates
                        .last()
                        .is_some_and(|&(prev_start, _)| prev_start > start)
                    {
                        candidates.pop();
                    }
                    candidates.push((start, idx + 1));
                }
            }
            _ => {}
        }
    }

    candidates
        .into_iter()
        .map(|(start, end)| &text[start..end])
        .collect()
}

fn format_empty_failure(label: &str, stop_reason: Option<&str>) -> Error {
    match sanitize_stop_reason(stop_reason) {
        Some(reason) => anyhow!("{label} was empty (stop_reason={reason})"),
        None => anyhow!("{label} was empty"),
    }
}

fn format_thinking_only_failure(label: &str, raw: &str, stop_reason: Option<&str>) -> Error {
    let meta = format_diagnostic_meta(raw.chars().count(), stop_reason);
    anyhow!("{label} contained only thinking content ({meta})")
}

fn format_parse_failure(
    label: &str,
    raw: &str,
    preview_source: &str,
    stop_reason: Option<&str>,
) -> Error {
    let meta = format_diagnostic_meta(raw.chars().count(), stop_reason);
    match redact_diagnostic_preview(preview_source) {
        Some(preview) => {
            anyhow!(
                "{label} did not contain a valid JSON verdict object ({meta}, preview: {preview})"
            )
        }
        None => anyhow!("{label} did not contain a valid JSON verdict object ({meta})"),
    }
}

fn format_diagnostic_meta(char_count: usize, stop_reason: Option<&str>) -> String {
    let mut parts = Vec::with_capacity(2);
    if let Some(reason) = sanitize_stop_reason(stop_reason) {
        parts.push(format!("stop_reason={reason}"));
    }
    parts.push(format!("chars={char_count}"));
    parts.join(", ")
}

fn sanitize_stop_reason(stop_reason: Option<&str>) -> Option<String> {
    let raw = stop_reason?;
    let stripped = ANSI_ESCAPE_RE.replace_all(raw, "");
    sanitize_single_line_checked(&stripped, STOP_REASON_MAX_CHARS).0
}

fn redact_diagnostic_preview(input: &str) -> Option<String> {
    let end = input.floor_char_boundary(REDACT_PREFIX_BYTES);
    let prefix = &input[..end];
    let stripped = ANSI_ESCAPE_RE.replace_all(prefix, "");
    let redacted = PEM_PRIVATE_KEY_RE.replace_all(&stripped, REDACTED);
    let redacted = AUTH_CREDENTIAL_RE.replace_all(&redacted, format!("${{1}}${{2}}{REDACTED}"));
    let redacted = URL_CREDENTIAL_RE.replace_all(&redacted, format!("${{1}}{REDACTED}@"));
    let redacted = KNOWN_SECRET_PREFIX_RE.replace_all(&redacted, REDACTED);
    let redacted = KV_SECRET_RE.replace_all(&redacted, format!("${{1}}{REDACTED}"));
    sanitize_single_line_checked(&redacted, DIAGNOSTIC_PREVIEW_CHARS).0
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision};

    use super::{
        DIAGNOSTIC_PREVIEW_CHARS, GuardVerdict, parse_permission_verdict, parse_verdict,
        redact_diagnostic_preview,
    };

    #[test]
    fn parses_raw_and_fenced_json_verdicts() {
        let cases = [
            (
                "raw allow",
                r#"{"ok": true, "systemMessage": "Keep changes small."}"#,
                GuardVerdict {
                    ok: true,
                    reason: None,
                    system_message: Some("Keep changes small.".to_owned()),
                    additional_context: None,
                },
            ),
            (
                "fenced block",
                indoc! {r#"
                    Review complete:
                    ```json
                    {"ok": false, "reason": "Missing unit tests"}
                    ```
                "#},
                GuardVerdict {
                    ok: false,
                    reason: Some("Missing unit tests".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
            (
                "tilde fence",
                indoc! {r#"
                    ~~~json
                    {"ok": true, "systemMessage": "Tilde fence ok."}
                    ~~~
                "#},
                GuardVerdict {
                    ok: true,
                    reason: None,
                    system_message: Some("Tilde fence ok.".to_owned()),
                    additional_context: None,
                },
            ),
            (
                "single-line fence",
                r#"```json {"ok": true, "additionalContext": "One-liner."} ```"#,
                GuardVerdict {
                    ok: true,
                    reason: None,
                    system_message: None,
                    additional_context: Some("One-liner.".to_owned()),
                },
            ),
            (
                "unclosed trailing fence",
                indoc! {r#"
                    ```json
                    {"ok": false, "reason": "Missing closing fence"}
                "#},
                GuardVerdict {
                    ok: false,
                    reason: Some("Missing closing fence".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
            (
                "fenced blocks take last valid verdict",
                indoc! {r#"
                    Example allow format:
                    ```json
                    {"ok": true}
                    ```
                    Actual verdict:
                    ```json
                    {"ok": false, "reason": "Blocked by policy"}
                    ```
                "#},
                GuardVerdict {
                    ok: false,
                    reason: Some("Blocked by policy".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
        ];

        for (label, input, expected) in cases {
            let parsed = parse_verdict(input, None).expect(label);
            assert_eq!(parsed, expected, "case `{label}`");
        }
    }

    #[test]
    fn parses_inline_and_nested_guard_verdicts() {
        let cases = [
            (
                "inline object in prose",
                r#"Verdict: {"ok": true, "additionalContext": "Verified."}"#,
                GuardVerdict {
                    ok: true,
                    reason: None,
                    system_message: None,
                    additional_context: Some("Verified.".to_owned()),
                },
            ),
            (
                "inline object after earlier braces and quotes in prose",
                r#"The user's "diff" inspected {foo: bar} snippet. Final verdict: {"ok": false, "reason": "Bad diff"}."#,
                GuardVerdict {
                    ok: false,
                    reason: Some("Bad diff".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
            (
                "inline object takes last valid verdict after earlier example",
                r#"If tests pass I would return {"ok": true}, but tests failed: {"ok": false, "reason": "Tests failed"}."#,
                GuardVerdict {
                    ok: false,
                    reason: Some("Tests failed".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
            (
                "outer ok false beats inner ok true",
                r#"{"ok": false, "reason": "Outer blocked", "nested": {"ok": true}}"#,
                GuardVerdict {
                    ok: false,
                    reason: Some("Outer blocked".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
        ];

        for (label, input, expected) in cases {
            let parsed = parse_verdict(input, None).expect(label);
            assert_eq!(parsed, expected, "case `{label}`");
        }
    }

    #[test]
    fn rejects_malformed_verdicts() {
        for raw in [
            "",
            "   ",
            "Looks good to me!",
            r#"{"ok": "yes"}"#,
            r#"{"reason": "no ok"}"#,
        ] {
            assert!(
                parse_verdict(raw, None).is_err(),
                "expected error for `{raw}`"
            );
        }
    }

    #[test]
    fn converts_verdict_into_plugin_hook_result() {
        let blocked = GuardVerdict {
            ok: false,
            reason: Some("  ".to_owned()),
            system_message: Some("ignored".to_owned()),
            additional_context: None,
        }
        .into_hook_result();
        assert!(blocked.block);
        assert_eq!(blocked.reason.as_deref(), Some("blocked by guard rule"));
        assert_eq!(blocked.system_message, None);

        let allowed = GuardVerdict {
            ok: true,
            reason: None,
            system_message: Some("Check passed.".to_owned()),
            additional_context: Some("Extra note.".to_owned()),
        }
        .into_hook_result();
        assert!(!allowed.block);
        assert_eq!(allowed.system_message.as_deref(), Some("Check passed."));
        assert_eq!(
            allowed.hook_specific_output,
            Some(HookSpecificOutput {
                additional_context: Some("Extra note.".to_owned()),
                ..HookSpecificOutput::default()
            })
        );
    }

    fn assert_permission_verdict_cases(
        cases: &[(&str, &str, Option<PermissionDecision>, Option<&str>)],
    ) {
        for &(label, raw, expected_decision, expected_reason) in cases {
            let result = parse_permission_verdict(raw, Some("end_turn")).expect(label);
            assert!(!result.block, "case `{label}`");
            let specific = result.hook_specific_output;
            assert_eq!(
                specific.as_ref().and_then(|s| s.permission_decision),
                expected_decision,
                "case `{label}`"
            );
            assert_eq!(
                specific
                    .as_ref()
                    .and_then(|s| s.permission_decision_reason.as_deref()),
                expected_reason,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn parses_three_way_permission_verdicts_and_legacy_guard_verdicts() {
        assert_permission_verdict_cases(&[
            (
                "allow",
                r#"{"decision": "allow", "reason": "Routine local build"}"#,
                Some(PermissionDecision::Allow),
                Some("Routine local build"),
            ),
            (
                "case-insensitive padded decision",
                r#"{"decision": "  ALLOW  ", "reason": "Uppercase decision"}"#,
                Some(PermissionDecision::Allow),
                Some("Uppercase decision"),
            ),
            (
                "ask in fenced block",
                indoc! {r#"
                    Needs confirmation:
                    ```json
                    {"decision": "Ask", "reason": "Pushes to remote"}
                    ```
                "#},
                Some(PermissionDecision::Ask),
                Some("Pushes to remote"),
            ),
            (
                "deny inline",
                r#"Verdict: {"decision": "DENY", "reason": "Deletes root"}"#,
                Some(PermissionDecision::Deny),
                Some("Deletes root"),
            ),
            (
                "legacy ok false maps to deny",
                r#"{"ok": false, "reason": "Legacy rule blocked"}"#,
                Some(PermissionDecision::Deny),
                Some("Legacy rule blocked"),
            ),
            (
                "legacy ok true has no permission decision",
                r#"{"ok": true}"#,
                None,
                None,
            ),
        ]);

        assert!(parse_permission_verdict("not json", None).is_err());
        assert!(parse_permission_verdict(r#"{"decision": "maybe"}"#, None).is_err());
    }

    #[test]
    fn parses_permission_verdict_normalization_and_extraction_edge_cases() {
        assert_permission_verdict_cases(&[
            (
                "trailing comma",
                r#"{"decision": "allow", "reason": "Trailing comma",}"#,
                Some(PermissionDecision::Allow),
                Some("Trailing comma"),
            ),
            (
                "literal newline in reason",
                "{\"decision\": \"allow\", \"reason\": \"Line one\nLine two\"}",
                Some(PermissionDecision::Allow),
                Some("Line one\nLine two"),
            ),
            (
                "leading UTF-8 BOM",
                "\u{feff}{\"decision\": \"allow\", \"reason\": \"BOM prefix\"}",
                Some(PermissionDecision::Allow),
                Some("BOM prefix"),
            ),
            (
                "think prefix with decoy JSON",
                "<think>Maybe {\"decision\": \"deny\", \"reason\": \"decoy\"}</think>\n{\"decision\": \"allow\", \"reason\": \"Safe local check\"}",
                Some(PermissionDecision::Allow),
                Some("Safe local check"),
            ),
            (
                "literal think tag inside reason",
                r#"{"decision": "allow", "reason": "Mentions <think> tag safely"}"#,
                Some(PermissionDecision::Allow),
                Some("Mentions <think> tag safely"),
            ),
            (
                "stray brace and quote in prose",
                r#"Don't say "no: {unclosed prose. {"decision": "allow", "reason": "Extracted"}"#,
                Some(PermissionDecision::Allow),
                Some("Extracted"),
            ),
            (
                "outer deny beats inner allow",
                r#"{"decision": "deny", "reason": "Outer deny", "echo": {"decision": "allow", "reason": "Inner allow"}}"#,
                Some(PermissionDecision::Deny),
                Some("Outer deny"),
            ),
        ]);
    }

    #[test]
    fn diagnostics_cover_empty_thinking_only_truncated_and_echoed_tool_input() {
        let empty_err = parse_permission_verdict("  \u{feff} ", Some("max_tokens"))
            .expect_err("empty response must fail")
            .to_string();
        assert!(empty_err.contains("was empty"));
        assert!(empty_err.contains("stop_reason=max_tokens"));

        let closed_think = parse_permission_verdict(
            "<THINK>private chain of thought token=secret123</THINK>",
            Some("end_turn"),
        )
        .expect_err("closed thinking-only must fail")
        .to_string();
        assert!(closed_think.contains("contained only thinking content"));
        assert!(closed_think.contains("stop_reason=end_turn"));
        assert!(!closed_think.contains("private chain of thought"));
        assert!(!closed_think.contains("secret123"));

        let unclosed_think = parse_permission_verdict(
            "<thinking>still analyzing private prompt",
            Some("max_tokens"),
        )
        .expect_err("unclosed thinking-only must fail")
        .to_string();
        assert!(unclosed_think.contains("contained only thinking content"));
        assert!(unclosed_think.contains("stop_reason=max_tokens"));
        assert!(!unclosed_think.contains("still analyzing"));

        let truncated = parse_permission_verdict(
            r#"{"decision": "allow", "reason": "truncated before closing"#,
            Some("max_tokens"),
        )
        .expect_err("truncated JSON must fail closed")
        .to_string();
        assert!(truncated.contains("stop_reason=max_tokens"));
        assert!(truncated.contains("chars="));
        assert!(truncated.contains("preview: "));

        let echoed = parse_permission_verdict(
            r#"{"tool_name": "bash", "tool_input": {"decision": "allow", "reason": "nested"}}"#,
            Some("end_turn"),
        )
        .expect_err("echoed tool_input must not match inner decision")
        .to_string();
        assert!(echoed.contains("did not contain a valid JSON verdict object"));
    }

    #[test]
    fn redacts_secrets_and_strips_ansi_without_mangling_max_tokens() {
        // cspell:ignore AKIAFAKEAWSKEY Blcn Nlcjpzd glpat xoxb
        let fake_secrets = [
            "FAKE_PEM_BODY_123456",
            "bearer_secret_xyz987",
            "dXNlcjpzdXBlcnNlY3JldA==",
            "urlpass_999",
            "sk-liveFAKEKEY1234567890",
            "ghp_FAKEGITHUBTOKEN123456",
            "github_pat_FAKEPAT1234567890",
            "glpat-FAKEGITLAB123456",
            "AKIAFAKEAWSKEY123456",
            "AIzaFAKEGOOGLEKEY123456",
            "xoxb-1234567890-FAKESLACK",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.FAKESIG",
            "kv_secret_value_abc",
            "truncated_unclosed_secret_val",
        ];

        let samples = [
            "-----BEGIN RSA PRIVATE KEY-----\nFAKE_PEM_BODY_123456",
            "Authorization: Bearer bearer_secret_xyz987",
            "Basic dXNlcjpzdXBlcnNlY3JldA==",
            "https://alice:urlpass_999@example.com/repo",
            "key sk-liveFAKEKEY1234567890",
            "token ghp_FAKEGITHUBTOKEN123456",
            "pat github_pat_FAKEPAT1234567890",
            "gl glpat-FAKEGITLAB123456",
            "aws AKIAFAKEAWSKEY123456",
            "gcp AIzaFAKEGOOGLEKEY123456",
            "slack xoxb-1234567890-FAKESLACK",
            "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.FAKESIG",
            r#"{"api_key": "kv_secret_value_abc", "max_tokens": 4096}"#,
            r#"{"custom_token": "truncated_unclosed_secret_val"#,
        ];

        for sample in samples {
            let preview = redact_diagnostic_preview(sample).expect("non-empty preview");
            assert!(
                preview.contains("[REDACTED]"),
                "expected redaction in `{preview}` from `{sample}`"
            );
            for secret in fake_secrets {
                assert!(
                    !preview.contains(secret),
                    "secret `{secret}` leaked in `{preview}`"
                );
            }
        }

        let max_tokens_err = parse_permission_verdict(
            "\x1b[31mError\x1b[0m \x1b]0;title\x07 max_tokens=4096 Bearer bearer_secret_xyz987",
            Some("max_tokens"),
        )
        .expect_err("malformed response must fail")
        .to_string();
        assert!(max_tokens_err.contains("stop_reason=max_tokens"));
        assert!(max_tokens_err.contains("max_tokens=4096"));
        assert!(max_tokens_err.contains("[REDACTED]"));
        assert!(!max_tokens_err.contains("bearer_secret_xyz987"));
        assert!(!max_tokens_err.contains('\x1b'));
        assert!(!max_tokens_err.contains("[31m"));
        assert!(!max_tokens_err.contains("title"));

        let long_input = "a".repeat(DIAGNOSTIC_PREVIEW_CHARS + 80);
        let preview = redact_diagnostic_preview(&long_input).expect("long preview");
        assert_eq!(preview.chars().count(), DIAGNOSTIC_PREVIEW_CHARS);
        assert!(preview.ends_with("..."));
    }
}
