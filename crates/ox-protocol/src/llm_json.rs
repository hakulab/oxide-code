//! Shared JSON extraction helpers for LLM responses wrapped in thinking tags, Markdown fences,
//! or surrounding prose.

use std::borrow::Cow;
use std::fmt::{self, Write as _};

use serde::de::DeserializeOwned;

/// Error returned by [`parse_llm_json`] and [`parse_llm_json_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmJsonError {
    /// Input contained only whitespace or a UTF-8 BOM.
    Empty,
    /// Input contained only `<thinking>` / `<think>` blocks and no JSON payload.
    ThinkingOnly,
    /// Input did not contain a valid JSON object matching the target type.
    NoValidJson {
        /// Trimmed text remaining after stripping thinking blocks, suitable for diagnostics.
        cleaned: String,
    },
}

impl fmt::Display for LlmJsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("response was empty"),
            Self::ThinkingOnly => {
                f.write_str("response contained only thinking blocks without a JSON payload")
            }
            Self::NoValidJson { .. } => f.write_str("response did not contain a valid JSON object"),
        }
    }
}

impl std::error::Error for LlmJsonError {}

/// Options controlling [`parse_llm_json_with_options`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LlmJsonOptions {
    /// When `true` (for example when a completion ended with `stop_reason = "max_tokens"`),
    /// require the response to be a direct JSON payload (optionally preceded by closed leading
    /// thinking blocks) and disable fenced or inline prose extraction.
    pub strict_truncation: bool,
}

impl LlmJsonOptions {
    /// Builds options from a completion's `stop_reason`, enabling `strict_truncation` when
    /// `stop_reason` is `"max_tokens"` (trimmed, case-insensitive).
    #[must_use]
    pub fn for_stop_reason(stop_reason: Option<&str>) -> Self {
        Self {
            strict_truncation: stop_reason
                .is_some_and(|reason| reason.trim().eq_ignore_ascii_case("max_tokens")),
        }
    }
}

/// Parses a JSON value `T` from an LLM response wrapped in thinking tags, Markdown fences, or
/// surrounding prose.
pub fn parse_llm_json<T: DeserializeOwned>(raw: &str) -> Result<T, LlmJsonError> {
    parse_llm_json_with_options(raw, LlmJsonOptions::default())
}

/// Parses a JSON value `T` from an LLM response with configurable truncation handling.
pub fn parse_llm_json_with_options<T: DeserializeOwned>(
    raw: &str,
    options: LlmJsonOptions,
) -> Result<T, LlmJsonError> {
    let trimmed = strip_bom_and_trim(raw);
    if trimmed.is_empty() {
        return Err(LlmJsonError::Empty);
    }

    if let Some(value) = try_parse_candidate::<T>(trimmed) {
        return Ok(value);
    }

    let thinking = strip_thinking_blocks(trimmed);
    let cleaned = thinking.text.trim();
    if cleaned.is_empty() && thinking.stripped {
        return Err(LlmJsonError::ThinkingOnly);
    }

    if thinking.stripped
        && (!options.strict_truncation || (thinking.only_leading && !thinking.had_unclosed))
        && let Some(value) = try_parse_candidate::<T>(cleaned)
    {
        return Ok(value);
    }

    if !options.strict_truncation
        && let Some(value) = try_extract_payload::<T>(cleaned)
    {
        return Ok(value);
    }

    Err(LlmJsonError::NoValidJson {
        cleaned: cleaned.to_owned(),
    })
}

/// Result of stripping `<thinking>` and `<think>` blocks from a model response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrippedThinking<'a> {
    /// Text remaining after removing thinking blocks.
    pub text: Cow<'a, str>,
    /// Whether at least one thinking block was removed.
    pub stripped: bool,
    /// Whether every removed thinking block appeared before any non-whitespace output.
    pub only_leading: bool,
    /// Whether a thinking open tag lacked a matching closing tag.
    pub had_unclosed: bool,
}

/// Strips a leading UTF-8 BOM and trims surrounding whitespace.
#[must_use]
pub fn strip_bom_and_trim(raw: &str) -> &str {
    raw.trim().trim_start_matches('\u{feff}').trim()
}

/// Attempts to deserialize `slice` as `T`, falling back to normalizing unescaped control
/// characters inside strings and trailing commas before `}` or `]`.
pub fn try_parse_candidate<T: DeserializeOwned>(slice: &str) -> Option<T> {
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

/// Removes `<thinking>...</thinking>` and `<think>...</think>` blocks outside JSON strings.
#[must_use]
pub fn strip_thinking_blocks(input: &str) -> StrippedThinking<'_> {
    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut copy_from = 0usize;
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut only_leading = true;
    let mut had_unclosed = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'<'
            && let Some((open_len, close_tag)) = match_thinking_open_tag(&input[i..])
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[copy_from..i]);
            if !buf.trim().is_empty() {
                only_leading = false;
            }
            let after_open = i + open_len;

            if let Some(rel_end) = find_ascii_case_insensitive(&input[after_open..], close_tag) {
                i = after_open + rel_end + close_tag.len();
                copy_from = i;
                continue;
            }

            had_unclosed = true;
            copy_from = bytes.len();
            break;
        }

        match b {
            b'"' if brace_depth > 0 => in_string = true,
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    let Some(mut stripped) = out else {
        return StrippedThinking {
            text: Cow::Borrowed(input),
            stripped: false,
            only_leading: false,
            had_unclosed: false,
        };
    };
    stripped.push_str(&input[copy_from..]);
    StrippedThinking {
        text: Cow::Owned(stripped),
        stripped: true,
        only_leading,
        had_unclosed,
    }
}

/// Extracts the last valid `T` JSON object from Markdown code fences or inline top-level objects.
pub fn try_extract_payload<T: DeserializeOwned>(cleaned: &str) -> Option<T> {
    let fenced =
        extract_fenced_blocks(cleaned)
            .into_iter()
            .rev()
            .find_map(|(block_start, block)| {
                extract_top_level_objects(block).into_iter().rev().find_map(
                    |(rel_end, candidate)| {
                        try_parse_candidate::<T>(candidate)
                            .map(|value| (block_start + rel_end, value))
                    },
                )
            });

    let inline = extract_top_level_objects(cleaned)
        .into_iter()
        .rev()
        .find_map(|(end, candidate)| try_parse_candidate::<T>(candidate).map(|value| (end, value)));

    match (fenced, inline) {
        (Some((fenced_end, fenced_val)), Some((inline_end, inline_val))) => {
            if fenced_end >= inline_end {
                Some(fenced_val)
            } else {
                Some(inline_val)
            }
        }
        (Some((_, value)), None) | (None, Some((_, value))) => Some(value),
        (None, None) => None,
    }
}

fn normalize_json_candidate(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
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
                c if c < '\x20' => {
                    _ = write!(out, "\\u{:04x}", u32::from(c));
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

fn match_thinking_open_tag(rest: &str) -> Option<(usize, &'static str)> {
    const OPEN_TAGS: [(&str, &str); 2] = [("<thinking>", "</thinking>"), ("<think>", "</think>")];

    for (open, close) in OPEN_TAGS {
        if rest.len() >= open.len()
            && rest.as_bytes()[..open.len()].eq_ignore_ascii_case(open.as_bytes())
        {
            return Some((open.len(), close));
        }
    }
    None
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let needle_bytes = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .position(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn extract_fenced_blocks(text: &str) -> Vec<(usize, &str)> {
    let mut blocks = Vec::new();
    let mut offset = 0usize;

    while let Some((open, fence_char)) = find_next_fence(&text[offset..]) {
        let fence_start = offset + open;
        let after_start = &text[fence_start..];
        let open_len = after_start.chars().take_while(|&c| c == fence_char).count();
        let body_start = fence_start + open_len;
        let after_open = &text[body_start..];

        let (raw_body, next_offset) = if let Some((close_start, close_end)) =
            find_closing_fence_line(after_open, fence_char, open_len)
        {
            (&after_open[..close_start], body_start + close_end)
        } else {
            (after_open, text.len())
        };

        if !raw_body.trim().is_empty() {
            blocks.push((body_start, raw_body));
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
    after_open: &str,
    fence_char: char,
    open_len: usize,
) -> Option<(usize, usize)> {
    let first_nl = after_open.find('\n')?;
    let mut line_start = first_nl + 1;

    while line_start < after_open.len() {
        let rest = &after_open[line_start..];
        let (line, line_end) = match rest.find('\n') {
            Some(rel_nl) => (&rest[..rel_nl], line_start + rel_nl + 1),
            None => (rest, after_open.len()),
        };
        let trimmed = line.trim();
        if trimmed.len() >= open_len && trimmed.chars().all(|c| c == fence_char) {
            return Some((line_start, line_end));
        }
        line_start = line_end;
    }

    None
}

fn extract_top_level_objects(text: &str) -> Vec<(usize, &str)> {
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
                    candidates.push((idx + 1, &text[obj_start..=idx]));
                }
            }
            _ => {}
        }
    }

    candidates
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use indoc::indoc;
    use serde::Deserialize;

    use super::{
        LlmJsonError, LlmJsonOptions, parse_llm_json, parse_llm_json_with_options,
        strip_bom_and_trim, strip_thinking_blocks, try_extract_payload, try_parse_candidate,
    };

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    struct Sample {
        ok: bool,
        note: Option<String>,
        #[serde(default)]
        items: Vec<u32>,
    }

    #[test]
    fn parse_llm_json_handles_errors_and_strict_truncation_options() {
        assert_eq!(
            parse_llm_json::<Sample>("  \u{feff}  "),
            Err(LlmJsonError::Empty)
        );
        assert_eq!(
            parse_llm_json::<Sample>("<think>only reasoning</think>"),
            Err(LlmJsonError::ThinkingOnly)
        );
        assert_eq!(
            parse_llm_json::<Sample>("Prose without JSON <think>hidden</think>"),
            Err(LlmJsonError::NoValidJson {
                cleaned: "Prose without JSON".to_owned(),
            })
        );

        let strict = LlmJsonOptions {
            strict_truncation: true,
        };
        let plain =
            parse_llm_json_with_options::<Sample>(r#"{"ok": true, "note": "plain"}"#, strict)
                .expect("direct JSON without thinking passes strict truncation");
        assert_eq!(plain.note.as_deref(), Some("plain"));

        let direct = parse_llm_json_with_options::<Sample>(
            r#"<think>checked</think>{"ok": true, "note": "direct"}"#,
            strict,
        )
        .expect("closed leading think + direct JSON passes strict truncation");
        assert_eq!(direct.note.as_deref(), Some("direct"));

        let fenced = indoc! {r#"
            ```json
            {"ok": true, "note": "fenced"}
            ```
        "#};
        assert!(parse_llm_json::<Sample>(fenced).is_ok());
        assert!(matches!(
            parse_llm_json_with_options::<Sample>(fenced, strict),
            Err(LlmJsonError::NoValidJson { .. })
        ));
        assert!(matches!(
            parse_llm_json_with_options::<Sample>(
                r#"{"ok": true} <think>afterthought</think>"#,
                strict
            ),
            Err(LlmJsonError::NoValidJson { .. })
        ));
        assert!(matches!(
            parse_llm_json_with_options::<Sample>(r#"{"ok": true} <think>cut off"#, strict),
            Err(LlmJsonError::NoValidJson { .. })
        ));
    }

    #[test]
    fn strips_bom_thinking_blocks_and_preserves_json_string_tags() {
        assert_eq!(
            strip_bom_and_trim("\u{feff}  {\"ok\": true}  "),
            r#"{"ok": true}"#
        );

        let no_thinking = r#"{"ok": true}"#;
        let borrowed = strip_thinking_blocks(no_thinking);
        assert!(matches!(borrowed.text, Cow::Borrowed(s) if s == no_thinking));
        assert!(!borrowed.stripped);
        assert!(!borrowed.only_leading);
        assert!(!borrowed.had_unclosed);

        let cases = [
            (
                "leading think with literal tag in JSON string",
                r#"<think>draft</think>{"ok": true, "note": "<think>literal</think>"}"#,
                r#"{"ok": true, "note": "<think>literal</think>"}"#,
                true,
                false,
            ),
            (
                "case-insensitive THINKING tag",
                r#"<THINKING>plan</THINKING>{"ok": true}"#,
                r#"{"ok": true}"#,
                true,
                false,
            ),
            (
                "escaped quote before tag inside JSON string",
                r#"<think>pre</think>{"ok": true, "note": "a \"<thinking>keep</thinking>\" b"}"#,
                r#"{"ok": true, "note": "a \"<thinking>keep</thinking>\" b"}"#,
                true,
                false,
            ),
            (
                "non-leading thinking block",
                r#"{"ok": true} <think>afterthought</think>"#,
                r#"{"ok": true} "#,
                false,
                false,
            ),
            (
                "unclosed leading thinking block",
                "<thinking>still reasoning",
                "",
                true,
                true,
            ),
            (
                "unclosed trailing think block",
                r#"{"ok": true} <think>cut off"#,
                r#"{"ok": true} "#,
                false,
                true,
            ),
        ];

        for (label, input, expected_text, expected_only_leading, expected_had_unclosed) in cases {
            let stripped = strip_thinking_blocks(input);
            assert!(stripped.stripped, "case `{label}`");
            assert_eq!(stripped.text.as_ref(), expected_text, "case `{label}`");
            assert_eq!(
                stripped.only_leading, expected_only_leading,
                "case `{label}`"
            );
            assert_eq!(
                stripped.had_unclosed, expected_had_unclosed,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn normalizes_json_candidates_and_rejects_unterminated_strings() {
        let with_newline = indoc! {r#"
            {"ok": true, "note": "line1
            line2",}"#
        };
        let parsed: Sample =
            try_parse_candidate(with_newline).expect("normalize trailing comma and newline");
        assert_eq!(
            parsed,
            Sample {
                ok: true,
                note: Some("line1\nline2".to_owned()),
                items: Vec::new(),
            }
        );

        let with_array_comma_and_controls =
            "{\"ok\": true, \"note\": \"a\rb\tc\x00d\x1fe\", \"items\": [1, 2, ]}";
        let parsed_ctrl: Sample = try_parse_candidate(with_array_comma_and_controls)
            .expect("normalize array trailing comma and control chars");
        assert_eq!(
            parsed_ctrl,
            Sample {
                ok: true,
                note: Some("a\rb\tc\x00d\x1fe".to_owned()),
                items: vec![1, 2],
            }
        );

        assert_eq!(
            try_parse_candidate::<Sample>(r#"{"ok": true, "note": "unterminated"#),
            None
        );
    }

    fn assert_extracted_cases(cases: &[(&str, &str, bool, Option<&str>)]) {
        for &(label, input, expected_ok, expected_note) in cases {
            let extracted: Sample = try_extract_payload(input)
                .unwrap_or_else(|| panic!("case `{label}` should extract payload"));
            assert_eq!(extracted.ok, expected_ok, "case `{label}`");
            assert_eq!(extracted.note.as_deref(), expected_note, "case `{label}`");
        }
    }

    #[test]
    fn extracts_fenced_tilde_and_unclosed_payloads() {
        assert_extracted_cases(&[
            (
                "backtick fence beats earlier inline",
                indoc! {r#"
                    Example: {"ok": false}
                    Final:
                    ```json
                    {"ok": true, "note": "fenced"}
                    ```
                "#},
                true,
                Some("fenced"),
            ),
            (
                "trailing inline beats earlier fenced block",
                indoc! {r#"
                    ```json
                    {"ok": false, "note": "earlier-fenced"}
                    ```
                    Final: {"ok": true, "note": "later-inline"}
                "#},
                true,
                Some("later-inline"),
            ),
            (
                "tilde fence",
                indoc! {r#"
                    ~~~json
                    {"ok": true, "note": "tilde"}
                    ~~~
                "#},
                true,
                Some("tilde"),
            ),
            (
                "unclosed fence",
                indoc! {r#"
                    ```json
                    {"ok": true, "note": "unclosed-fence"}
                "#},
                true,
                Some("unclosed-fence"),
            ),
            (
                "fenced JSON with triple backticks and tildes inside string",
                indoc! {r#"
                    ```json
                    {"ok": true, "note": "Uses ```rust code``` and ~~~md~~~"}
                    ```
                "#},
                true,
                Some("Uses ```rust code``` and ~~~md~~~"),
            ),
            (
                "fenced prose followed by JSON",
                indoc! {r#"
                    ```
                    Evaluation complete:
                    {"ok": true, "note": "fenced-prose"}
                    ```
                "#},
                true,
                Some("fenced-prose"),
            ),
            (
                "unmatched opening brace in prose before fenced JSON",
                indoc! {r#"
                    Inspecting {unclosed snippet:
                    ```json
                    {"ok": false, "note": "fenced-after-unmatched"}
                    ```
                "#},
                false,
                Some("fenced-after-unmatched"),
            ),
        ]);
    }

    #[test]
    fn extracts_inline_nested_escaped_and_reverse_fallback_payloads() {
        assert_extracted_cases(&[
            (
                "reverse fallback skips trailing non-matching object",
                r#"Result: {"ok": true, "note": "valid"} Metadata: {"other": 123}"#,
                true,
                Some("valid"),
            ),
            (
                "outer object beats conflicting nested valid object",
                r#"Decision: {"ok": false, "note": "outer", "nested": {"ok": true, "note": "inner"}}"#,
                false,
                Some("outer"),
            ),
            (
                "escaped quotes and braces inside JSON string",
                r#"Result: {"ok": true, "note": "Escaped \"quote\" and } brace { ok"}"#,
                true,
                Some(r#"Escaped "quote" and } brace { ok"#),
            ),
            (
                "stray closing brace and quotes in prose before inline JSON",
                r#"Don't say "no}: {foo} prose. {"ok": true, "note": "after-stray"}"#,
                true,
                Some("after-stray"),
            ),
        ]);
    }
}
