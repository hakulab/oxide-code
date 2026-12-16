//! Structured JSON verdict parsing for guard hook model responses.

use anyhow::{Result, bail};
use ox_protocol::plugin::{HookSpecificOutput, PluginHookResult};
use serde::Deserialize;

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
pub fn parse_verdict(raw: &str) -> Result<GuardVerdict> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("guard response was empty");
    }

    if let Ok(verdict) = serde_json::from_str::<GuardVerdict>(trimmed) {
        return Ok(verdict);
    }

    for block in extract_fenced_blocks(trimmed).into_iter().rev() {
        if let Ok(verdict) = serde_json::from_str::<GuardVerdict>(block.trim()) {
            return Ok(verdict);
        }
    }

    for (start, _) in trimmed.match_indices('{').rev() {
        if let Some(Ok(verdict)) = serde_json::Deserializer::from_str(&trimmed[start..])
            .into_iter::<GuardVerdict>()
            .next()
        {
            return Ok(verdict);
        }
    }

    bail!("guard response did not contain a valid JSON verdict object")
}

fn extract_fenced_blocks(text: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = text;

    while let Some(open) = rest.find("```") {
        let after_ticks = &rest[open + 3..];
        let Some(newline) = after_ticks.find('\n') else {
            break;
        };
        let body_start = &after_ticks[newline + 1..];
        let Some(close) = body_start.find("```") else {
            break;
        };
        blocks.push(&body_start[..close]);
        rest = &body_start[close + 3..];
    }

    blocks
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_protocol::plugin::HookSpecificOutput;

    use super::{GuardVerdict, parse_verdict};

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
                "inline object after earlier braces in prose",
                r#"Inspected {foo: bar} snippet. Final verdict: {"ok": false, "reason": "Bad diff"}."#,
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
                "#
                },
                GuardVerdict {
                    ok: false,
                    reason: Some("Blocked by policy".to_owned()),
                    system_message: None,
                    additional_context: None,
                },
            ),
        ];

        for (label, input, expected) in cases {
            let parsed = parse_verdict(input).expect(label);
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
            assert!(parse_verdict(raw).is_err(), "expected error for `{raw}`");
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
}
