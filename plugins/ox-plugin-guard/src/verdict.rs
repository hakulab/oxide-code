//! Structured JSON verdict parsing for guard hook model responses.

use anyhow::{Result, bail};
use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision, PluginHookResult};
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Three-way permission verdict returned by a `PermissionRequest` guard evaluator.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionVerdict {
    /// Permission decision (`allow`, `deny`, or `ask`).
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
pub fn parse_verdict(raw: &str) -> Result<GuardVerdict> {
    parse_json_payload(raw, "guard response")
}

/// Parses a `PermissionRequest` verdict into a [`PluginHookResult`].
///
/// Accepts a three-way [`PermissionVerdict`] (`allow` / `deny` / `ask`) or a backward-compatible
/// [`GuardVerdict`] (`{"ok": false, ...}` mapped to [`PermissionDecision::Deny`], and
/// `{"ok": true, ...}` passing through with optional messages).
pub fn parse_permission_verdict(raw: &str) -> Result<PluginHookResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("permission classifier response was empty");
    }

    if let Some(verdict) = try_parse_json_payload::<PermissionVerdict>(trimmed) {
        return Ok(verdict.into_hook_result());
    }

    if let Some(legacy) = try_parse_json_payload::<GuardVerdict>(trimmed) {
        if !legacy.ok {
            return Ok(PermissionVerdict {
                decision: PermissionDecision::Deny,
                reason: Some(
                    trim_non_empty(legacy.reason)
                        .unwrap_or_else(|| "blocked by guard rule".to_owned()),
                ),
            }
            .into_hook_result());
        }
        return Ok(legacy.into_hook_result());
    }

    bail!("permission classifier response did not contain a valid JSON verdict object")
}

fn parse_json_payload<T: DeserializeOwned>(raw: &str, label: &str) -> Result<T> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{label} was empty");
    }
    try_parse_json_payload(trimmed)
        .ok_or_else(|| anyhow::anyhow!("{label} did not contain a valid JSON verdict object"))
}

fn try_parse_json_payload<T: DeserializeOwned>(trimmed: &str) -> Option<T> {
    if let Ok(value) = serde_json::from_str::<T>(trimmed) {
        return Some(value);
    }

    for block in extract_fenced_blocks(trimmed).into_iter().rev() {
        if let Ok(value) = serde_json::from_str::<T>(block.trim()) {
            return Some(value);
        }
    }

    for (start, _) in trimmed.match_indices('{').rev() {
        if let Some(Ok(value)) = serde_json::Deserializer::from_str(&trimmed[start..])
            .into_iter::<T>()
            .next()
        {
            return Some(value);
        }
    }

    None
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
    use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision};

    use super::{GuardVerdict, parse_permission_verdict, parse_verdict};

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
                "#
                },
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

    #[test]
    fn parses_three_way_permission_verdicts_and_legacy_guard_verdicts() {
        let cases = [
            (
                "allow",
                r#"{"decision": "allow", "reason": "Routine local build"}"#,
                Some(PermissionDecision::Allow),
                Some("Routine local build"),
            ),
            (
                "ask in fenced block",
                indoc! {r#"
                    Needs confirmation:
                    ```json
                    {"decision": "ask", "reason": "Pushes to remote"}
                    ```
                "#
                },
                Some(PermissionDecision::Ask),
                Some("Pushes to remote"),
            ),
            (
                "deny inline",
                r#"Verdict: {"decision": "deny", "reason": "Deletes root"}"#,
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
        ];

        for (label, raw, expected_decision, expected_reason) in cases {
            let result = parse_permission_verdict(raw).expect(label);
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

        assert!(parse_permission_verdict("not json").is_err());
        assert!(parse_permission_verdict(r#"{"decision": "maybe"}"#).is_err());
    }
}
