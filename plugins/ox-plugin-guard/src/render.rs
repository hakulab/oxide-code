//! Lightweight `{{field}}` template interpolation and default evaluator system prompt.

use indoc::indoc;
use serde_json::Value;

/// Default system prompt instructing the evaluator model to return a strict JSON verdict.
pub const DEFAULT_SYSTEM_PROMPT: &str = indoc! {r#"
    You are a strict guard hook evaluator for an AI coding agent.
    Inspect the provided event context and respond with ONLY a single JSON object (no surrounding prose):
    - To allow the action: {"ok": true} (optionally include "systemMessage": "..." to pass guidance to the agent).
    - To block the action: {"ok": false, "reason": "concise explanation of what failed and how to fix it"}.
"#};

const SUPPORTED_FIELDS: &[&str] = &[
    "event",
    "cwd",
    "session_id",
    "prompt",
    "tool_name",
    "tool_input",
    "tool_output",
    "tool_is_error",
    "reason",
    "trigger",
    "custom_instructions",
    "turn",
    "last_assistant_message",
    "stop_block_count",
    "wait_kind",
];

/// Renders `template` by replacing `{{field}}` placeholders with values from `hook_input`.
///
/// Recognized `HookInput` fields expand in a single pass so substituted values containing `{{...}}`
/// are never re-expanded. Missing recognized fields render as empty strings, while unrecognized
/// placeholders remain verbatim.
pub fn render_template(template: &str, hook_input: &Value) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];

        let Some(close) = after_open.find("}}") else {
            out.push_str(&rest[open..]);
            return out;
        };

        let raw_key = &after_open[..close];
        let key = raw_key.trim();
        if SUPPORTED_FIELDS.contains(&key) {
            if let Some(value) = hook_input.get(key) {
                format_json_field(value, &mut out);
            }
        } else {
            out.push_str(&rest[open..open + 2 + close + 2]);
        }

        rest = &after_open[close + 2..];
    }

    out.push_str(rest);
    out
}

fn format_json_field(value: &Value, out: &mut String) {
    match value {
        Value::Null => {}
        Value::String(s) => out.push_str(s),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::Array(_) | Value::Object(_) => {
            if let Ok(encoded) = serde_json::to_string(value) {
                out.push_str(&encoded);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;

    use super::render_template;

    #[test]
    fn interpolates_hook_input_fields_without_re_expanding_substituted_values() {
        let input = json!({
            "event": "PreToolUse",
            "cwd": "/home/u/src/app",
            "session_id": "session-1",
            "tool_name": "bash",
            "tool_input": { "command": "echo {{cwd}}" },
            "reason": "policy check",
            "stop_block_count": 2,
            "wait_kind": "idle_prompt",
        });

        let template = indoc! {"
            event={{event}}
            cwd={{cwd}}
            session={{session_id}}
            tool={{tool_name}}
            input={{tool_input}}
            output={{tool_output}}
            reason={{reason}}
            blocks={{stop_block_count}}
            wait_kind={{wait_kind}}
            unknown={{not_a_field}}
        "};

        let rendered = render_template(template, &input);

        let expected = indoc! {r#"
            event=PreToolUse
            cwd=/home/u/src/app
            session=session-1
            tool=bash
            input={"command":"echo {{cwd}}"}
            output=
            reason=policy check
            blocks=2
            wait_kind=idle_prompt
            unknown={{not_a_field}}
        "#};
        assert_eq!(rendered, expected);
    }

    #[test]
    fn preserves_unclosed_braces() {
        let input = json!({ "event": "Stop" });
        assert_eq!(
            render_template("prefix {{event}} trailing {{unclosed", &input),
            "prefix Stop trailing {{unclosed"
        );
    }
}
