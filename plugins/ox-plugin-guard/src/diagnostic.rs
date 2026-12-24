//! ANSI stripping, secret redaction, and failure diagnostic formatting for guard responses.

use std::borrow::Cow;
use std::sync::LazyLock;

use anyhow::{Error, anyhow};
use ox_protocol::display::{sanitize_single_line_checked, strip_ansi_and_controls_with};
use regex::Regex;

const REDACT_PREFIX_BYTES: usize = 4_096;
const DIAGNOSTIC_PREVIEW_CHARS: usize = 160;
const DIAGNOSTIC_TEXT_MAX_CHARS: usize = 512;
const STOP_REASON_MAX_CHARS: usize = 64;

// Matches double-quoted, single-quoted, and JSON-escaped secret values, including values truncated
// before their closing quote or on an unpaired trailing backslash.
const QUOTED_SECRET_VALUE: &str = r#"\\"(?:[^"\\]|\\[^"])*(?:\\"|"|\\?$)|"(?:(?s:\\.)|[^"\\])*(?:"|\\?$)|'(?:(?s:\\.)|[^'\\])*(?:'|\\?$)"#;

// Matches a prior `[REDACTED]` placeholder case-sensitively so unquoted value classes consume it
// whole without leaving a stray `]` or stopping before a trailing secret suffix.
const REDACTED_TOKEN: &str = r"(?-i:\[REDACTED\])";

// Matches PEM private key blocks, including truncated blocks extending to end of input.
static PEM_PRIVATE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
    )
    .expect("valid PEM private key regex")
});

// Matches Authorization headers (quoted, unquoted, or JSON-escaped) and Bearer / Basic credentials.
static AUTH_CREDENTIAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)(\bauthorization\\?["']?\s*[:=]\s*)(?:{QUOTED_SECRET_VALUE}|(?:{REDACTED_TOKEN}|[^\r\n}}\]])+)|(?i)(\bbearer\s+)(?:{REDACTED_TOKEN}|[^\s"'\\,;}}\]])+|(?i)(\bbasic\s+)[A-Za-z0-9+/=_-]{{12,}}"#,
    ))
    .expect("valid auth credential regex")
});

// Matches embedded credentials in URLs (`scheme://user:pass@host`).
static URL_CREDENTIAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^\s/@:]+:[^\s/@]+@")
        .expect("valid URL credential regex")
});

// Matches known API key prefixes and JWTs, including truncated tails.
static KNOWN_SECRET_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        // cspell:disable-next-line
        r"\b(?:sk[-_][A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9_]{8,}|github_pat_[A-Za-z0-9_]{8,}|glpat-[A-Za-z0-9_-]{8,}|(?:AKIA|ASIA)[0-9A-Z]{12,}|AIza[0-9A-Za-z_-]{12,}|xox[baprs]-[A-Za-z0-9-]{8,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_.-]*)",
    )
    .expect("valid known secret prefix regex")
});

// Matches key-value secret assignments, including JSON-escaped and truncated quoted values.
static KV_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)((?:\\?["'])?(?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|id[_-]?token|client[_-]?secret|secret[_-]?access[_-]?key|secret[_-]?key|private[_-]?key|password|passwd|pwd|secret|credential|x-api-key|(?:[A-Za-z0-9_-]*[_-])?token)\b(?:\\?["'])?\s*[:=]\s*)(?:{QUOTED_SECRET_VALUE}|(?:{REDACTED_TOKEN}|[^\s,;}}\]])+)"#,
    ))
    .expect("valid key-value secret regex")
});

static REDACTION_RULES: &[(&LazyLock<Regex>, &str)] = &[
    (&PEM_PRIVATE_KEY_RE, "[REDACTED]"),
    (&AUTH_CREDENTIAL_RE, "${1}${2}${3}[REDACTED]"),
    (&URL_CREDENTIAL_RE, "${1}[REDACTED]@"),
    (&KNOWN_SECRET_PREFIX_RE, "[REDACTED]"),
    (&KV_SECRET_RE, "${1}[REDACTED]"),
];

pub(crate) fn format_empty_failure(label: &str, stop_reason: Option<&str>) -> Error {
    match sanitize_stop_reason(stop_reason) {
        Some(reason) => anyhow!("{label} was empty (stop_reason={reason})"),
        None => anyhow!("{label} was empty"),
    }
}

pub(crate) fn format_thinking_only_failure(
    label: &str,
    raw: &str,
    stop_reason: Option<&str>,
) -> Error {
    let meta = format_diagnostic_meta(raw.chars().count(), stop_reason);
    anyhow!("{label} contained only thinking content ({meta})")
}

pub(crate) fn format_parse_failure(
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
    sanitize_single_line_checked(stop_reason?, STOP_REASON_MAX_CHARS).0
}

/// Strips ANSI escapes, redacts secrets, and normalizes diagnostic error text onto a single line.
pub(crate) fn redact_diagnostic_text(input: &str) -> String {
    redact_text_with_limit(input, DIAGNOSTIC_TEXT_MAX_CHARS).unwrap_or_default()
}

fn redact_diagnostic_preview(input: &str) -> Option<String> {
    redact_text_with_limit(input, DIAGNOSTIC_PREVIEW_CHARS)
}

fn redact_text_with_limit(input: &str, max_chars: usize) -> Option<String> {
    let end = input.floor_char_boundary(REDACT_PREFIX_BYTES);
    let mut text = strip_ansi_escapes(&input[..end]);
    for &(regex, replacement) in REDACTION_RULES {
        if let Cow::Owned(replaced) = regex.replace_all(&text, replacement) {
            text = Cow::Owned(replaced);
        }
    }
    sanitize_single_line_checked(&text, max_chars).0
}

fn strip_ansi_escapes(input: &str) -> Cow<'_, str> {
    strip_ansi_and_controls_with(input, |byte| {
        matches!(byte, b'\n' | b'\r' | b'\t').then_some(char::from(byte))
    })
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::{
        DIAGNOSTIC_PREVIEW_CHARS, REDACT_PREFIX_BYTES, STOP_REASON_MAX_CHARS,
        redact_diagnostic_preview, redact_diagnostic_text, sanitize_stop_reason,
    };

    #[test]
    fn redacts_pem_auth_and_url_credentials() {
        // cspell:ignore Blcn Nlcjpzd SSWS ssws
        assert_redacted_cases(&[
            (
                "unclosed PEM",
                indoc! {"
                    -----BEGIN RSA PRIVATE KEY-----
                    FAKE_PEM_BODY_123456"
                },
                "[REDACTED]",
            ),
            (
                "closed PEM with trailing text",
                indoc! {"
                    before -----BEGIN PRIVATE KEY-----
                    FAKE_PEM_BODY_123456
                    -----END PRIVATE KEY----- after"
                },
                "before [REDACTED] after",
            ),
            (
                "Authorization Bearer",
                "Authorization: Bearer bearer_secret_xyz987",
                "Authorization: [REDACTED]",
            ),
            (
                "Authorization ApiKey",
                "Authorization: ApiKey secret_api_val_123",
                "Authorization: [REDACTED]",
            ),
            (
                "Authorization Bot",
                "Authorization: Bot bot_secret_token_123",
                "Authorization: [REDACTED]",
            ),
            (
                "Authorization SSWS",
                "Authorization: SSWS ssws_secret_token_123",
                "Authorization: [REDACTED]",
            ),
            (
                "Authorization Digest preserves next header line",
                indoc! {r#"
                    Authorization: Digest username="u", response="deadbeef"
                    Host: example.com"#
                },
                "Authorization: [REDACTED] Host: example.com",
            ),
            (
                "JSON-escaped Authorization",
                r#"{\"Authorization\": \"ApiKey secret\", \"ok\": true}"#,
                r#"{\"Authorization\": [REDACTED], \"ok\": true}"#,
            ),
            (
                "truncated Authorization ending with trailing backslash",
                r#"{"Authorization": "Bearer secret}tail\"#,
                r#"{"Authorization": [REDACTED]"#,
            ),
            (
                "Authorization with PEM private key avoids trailing bracket",
                indoc! {"
                    Authorization: -----BEGIN PRIVATE KEY-----
                    FAKE_PEM_BODY_123456
                    -----END PRIVATE KEY-----"
                },
                "Authorization: [REDACTED]",
            ),
            (
                "standalone Bearer",
                "prefix Bearer bearer_secret_xyz987 suffix",
                "prefix Bearer [REDACTED] suffix",
            ),
            (
                "standalone Bearer with prior redaction and suffix",
                "prefix Bearer [REDACTED]/secret_tail suffix",
                "prefix Bearer [REDACTED] suffix",
            ),
            (
                "standalone Basic",
                "Basic dXNlcjpzdXBlcnNlY3JldA==",
                "Basic [REDACTED]",
            ),
            ("short non-secret Basic phrase", "Basic info", "Basic info"),
            (
                "URL credentials",
                "https://alice:urlpass_999@example.com/repo",
                "https://[REDACTED]@example.com/repo",
            ),
        ]);
    }

    #[test]
    fn redacts_known_secret_prefixes_and_jwt_tokens() {
        // cspell:ignore AKIAFAKEAWSKEY glpat xoxb
        assert_redacted_cases(&[
            (
                "OpenAI sk prefix",
                "key sk-liveFAKEKEY1234567890",
                "key [REDACTED]",
            ),
            (
                "GitHub classic token",
                "token ghp_FAKEGITHUBTOKEN123456",
                "token [REDACTED]",
            ),
            (
                "GitHub fine-grained PAT",
                "pat github_pat_FAKEPAT1234567890",
                "pat [REDACTED]",
            ),
            ("GitLab PAT", "gl glpat-FAKEGITLAB123456", "gl [REDACTED]"),
            (
                "AWS access key ID",
                "aws AKIAFAKEAWSKEY123456",
                "aws [REDACTED]",
            ),
            (
                "Google API key",
                "gcp AIzaFAKEGOOGLEKEY123456",
                "gcp [REDACTED]",
            ),
            (
                "Slack token",
                "slack xoxb-1234567890-FAKESLACK",
                "slack [REDACTED]",
            ),
            (
                "JWT",
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.FAKESIG",
                "jwt [REDACTED]",
            ),
        ]);
    }

    #[test]
    fn redacts_kv_secrets_and_truncated_quoted_values() {
        assert_redacted_cases(&[
            (
                "JSON api_key preserves max_tokens",
                r#"{"api_key": "kv_secret_value_abc", "max_tokens": 4096}"#,
                r#"{"api_key": [REDACTED], "max_tokens": 4096}"#,
            ),
            (
                "truncated custom_token",
                r#"{"custom_token": "truncated_unclosed_secret_val"#,
                r#"{"custom_token": [REDACTED]"#,
            ),
            (
                "JSON-escaped api_key",
                r#"{\"api_key\": \"secret\", \"ok\": true}"#,
                r#"{\"api_key\": [REDACTED], \"ok\": true}"#,
            ),
            (
                "truncated JSON-escaped api_key",
                r#"{\"api_key\": \"secret"#,
                r#"{\"api_key\": [REDACTED]"#,
            ),
            (
                "truncated double-quoted api_key ending with trailing backslash",
                r#"{"api_key": "secret word\"#,
                r#"{"api_key": [REDACTED]"#,
            ),
            (
                "truncated single-quoted api_key ending with trailing backslash",
                r"api_key='secret word\",
                "api_key=[REDACTED]",
            ),
            (
                "truncated JSON-escaped api_key ending with trailing backslash",
                r#"{\"api_key\": \"secret word\"#,
                r#"{\"api_key\": [REDACTED]"#,
            ),
            (
                "kv assignment with known prefix avoids double redaction",
                "api_key=sk-liveFAKEKEY1234567890 other=1",
                "api_key=[REDACTED] other=1",
            ),
            (
                "kv assignment with known prefix and trailing suffix redacts whole value",
                "api_key=sk-liveFAKEKEY1234567890/secret_tail other=1",
                "api_key=[REDACTED] other=1",
            ),
            (
                "kv assignment with prefix before known token redacts whole value",
                "api_key=prefix/sk-liveFAKEKEY1234567890 other=1",
                "api_key=[REDACTED] other=1",
            ),
            (
                "multiline quoted secret with backslash newline",
                indoc! {r#"
                    {"api_key": "line1\
                    line2", "ok": true}"#
                },
                r#"{"api_key": [REDACTED], "ok": true}"#,
            ),
            (
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SECRET_ACCESS_KEY=fake_secret other=1",
                "AWS_SECRET_ACCESS_KEY=[REDACTED] other=1",
            ),
            (
                "plain max_tokens assignment preserved",
                "max_tokens=4096",
                "max_tokens=4096",
            ),
        ]);
    }

    #[test]
    fn strips_ansi_and_c1_escape_sequences() {
        let cases = [
            ("SGR", "\x1b[31mError\x1b[0m ok", Some("Error ok")),
            ("truncated CSI", "before \x1b[31", Some("before")),
            ("7-bit OSC with BEL", "a \x1b]0;title\x07 b", Some("a b")),
            (
                "7-bit OSC with ST",
                "a \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
                Some("a link"),
            ),
            (
                "unclosed 7-bit OSC",
                "before \x1b]0;unclosed title",
                Some("before"),
            ),
            ("8-bit CSI", "\u{009b}31mRed\u{009b}0m", Some("Red")),
            (
                "8-bit OSC and ST",
                "a \u{009d}0;title\u{009c} b",
                Some("a b"),
            ),
            (
                "7-bit DCS",
                concat!("a \x1bP", "ignored", "\x1b\\ b"),
                Some("a b"),
            ),
            (
                "8-bit DCS and ST",
                "a \u{0090}ignored\u{009c} b",
                Some("a b"),
            ),
            (
                "7-bit SOS",
                concat!("a \x1bX", "ignored", "\x1b\\ b"),
                Some("a b"),
            ),
            ("7-bit PM", "a \x1b^ignored\x1b\\ b", Some("a b")),
            ("7-bit APC", "a \x1b_ignored\x1b\\ b", Some("a b")),
            (
                "ANSI-only input",
                "\x1b[31m\x1b[0m\x1b]0;title\x07\u{009b}2K",
                None,
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(
                redact_diagnostic_preview(input).as_deref(),
                expected,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn sanitizes_and_truncates_stop_reason() {
        let cases = [
            ("none", None, None),
            ("empty", Some(""), None),
            ("whitespace only", Some("   \t\r\n  "), None),
            (
                "ANSI only",
                Some("\x1b[31m\x1b[0m\u{009d}0;title\u{009c}"),
                None,
            ),
            (
                "ANSI wrapped",
                // cspell:disable-next-line
                Some("\x1b[31mmax_tokens\x1b[0m"),
                Some("max_tokens"),
            ),
            (
                "multiline and control chars",
                Some("line one\r\n\tline two\x07"),
                Some("line one line two"),
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(
                sanitize_stop_reason(input).as_deref(),
                expected,
                "case `{label}`"
            );
        }

        let long_reason = "r".repeat(STOP_REASON_MAX_CHARS + 12);
        let sanitized = sanitize_stop_reason(Some(&long_reason)).expect("truncated stop reason");
        assert_eq!(sanitized.chars().count(), STOP_REASON_MAX_CHARS);
        assert!(sanitized.ends_with("..."));
    }

    #[test]
    fn handles_utf8_boundary_straddling_and_long_preview_truncation() {
        let straddling = format!("{}ok🦀tail", " ".repeat(REDACT_PREFIX_BYTES - 3));
        assert_eq!(
            redact_diagnostic_preview(&straddling).as_deref(),
            Some("ok")
        );

        let long_input = "a".repeat(DIAGNOSTIC_PREVIEW_CHARS + 80);
        let preview = redact_diagnostic_preview(&long_input).expect("long preview");
        assert_eq!(preview.chars().count(), DIAGNOSTIC_PREVIEW_CHARS);
        assert!(preview.ends_with("..."));
    }

    #[test]
    fn redact_diagnostic_text_strips_secrets_and_ansi_across_single_line() {
        let raw = indoc! {"
            \x1b[31mRPC failed\x1b[0m
            Authorization: Bearer top_secret_xyz
            url=https://user:pass123@api.example.com key=sk-liveFAKEKEY1234567890"
        };
        let redacted = redact_diagnostic_text(raw);
        assert!(!redacted.contains('\n'), "expected single line: {redacted}");
        assert!(!redacted.contains('\x1b'), "ANSI leaked: {redacted}");
        assert!(
            !redacted.contains("top_secret_xyz"),
            "Bearer leaked: {redacted}"
        );
        assert!(
            !redacted.contains("pass123"),
            "URL credential leaked: {redacted}"
        );
        assert!(
            !redacted.contains("FAKEKEY1234567890"),
            "API key leaked: {redacted}"
        );
        assert!(
            redacted.contains("RPC failed") && redacted.contains("[REDACTED]"),
            "got: {redacted}"
        );
    }

    fn assert_redacted_cases(cases: &[(&str, &str, &str)]) {
        for &(label, input, expected) in cases {
            assert_eq!(
                redact_diagnostic_preview(input).as_deref(),
                Some(expected),
                "case `{label}`"
            );
        }
    }
}
