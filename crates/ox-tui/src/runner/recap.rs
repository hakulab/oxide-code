//! Cache-safe session recap prompt construction and session-age helpers.

use std::time::Duration;

use indoc::indoc;
use ox_core::message::{ContentBlock, Message, Role};
use ox_protocol::budget::truncate_chars_with_marker;
use ox_protocol::plugin::{HostCompleteParams, ReasoningEffort};

use crate::style::config::TuiRecapConfig;

pub(super) const RECAP_NOTICE_KEY: &str = "recap.loading";

const MAX_RECAP_MESSAGES: usize = 24;
const MAX_RECAP_PROMPT_CHARS: usize = 16_000;
const MAX_RECAP_BLOCK_CHARS: usize = 1_500;
const RECAP_MAX_TOKENS: u32 = 2_048;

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
        reasoning_effort: Some(ReasoningEffort::Off),
        max_tokens: Some(RECAP_MAX_TOKENS),
        session_id: session_id.map(ToOwned::to_owned),
        timeout_ms: None,
    }
}

pub(super) fn is_session_older_than(updated_at_ms: i64, now_ms: i64, threshold: Duration) -> bool {
    let threshold_ms = i64::try_from(threshold.as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_sub(updated_at_ms) >= threshold_ms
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
            ContentBlock::Text { text, .. } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(truncate_chars_with_marker(
                        trimmed,
                        MAX_RECAP_BLOCK_CHARS,
                        "...",
                    ));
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
                        truncate_chars_with_marker(trimmed, MAX_RECAP_BLOCK_CHARS / 2, "...")
                    ));
                }
            }
            ContentBlock::Reasoning { .. } | ContentBlock::RedactedReasoning { .. } => {}
            ContentBlock::Attachment { media_type, .. } => {
                parts.push(format!("[attachment: {media_type}]"));
            }
            ContentBlock::ServerToolUse { name, .. } => {
                parts.push(format!("[server tool: {name}]"));
            }
            ContentBlock::ServerToolResult {
                content, is_error, ..
            } => {
                let summary = ox_core::message::format_server_tool_result(content, *is_error);
                parts.push(format!(
                    "[server tool result: {}]",
                    truncate_chars_with_marker(&summary, MAX_RECAP_BLOCK_CHARS / 2, "...")
                ));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("{role}:\n{}", parts.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use indoc::indoc;
    use ox_core::agent::run_host_complete_cancellable;
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::Wire;
    use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
    use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
    use ox_core::test_support::{ScriptedWire, text_turn};
    use ox_protocol::plugin::ReasoningEffort;
    use serde_json::json;

    use super::{MAX_RECAP_BLOCK_CHARS, MAX_RECAP_PROMPT_CHARS, build_recap_params};
    use crate::style::config::TuiRecapConfig;

    #[test]
    fn build_recap_params_formats_blocks_omits_reasoning_and_truncates_utf8() {
        let long_utf8 = "é".repeat(MAX_RECAP_BLOCK_CHARS + 25);
        let messages = vec![
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Reasoning {
                        text: "private chain of thought".into(),
                        signature: None,
                        wire: None,
                    },
                    ContentBlock::RedactedReasoning {
                        data: "opaque-redacted-payload".into(),
                        wire: None,
                    },
                ],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::Text {
                    text: "   \n\t  ".into(),
                    citations: Vec::new(),
                }],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text(long_utf8),
                    ContentBlock::Attachment {
                        media_type: "image/png".into(),
                        filename: Some("diagram.png".into()),
                        source: AttachmentSource::Base64 {
                            data: "aGVsbG8=".into(),
                        },
                    },
                ],
            ),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Reasoning {
                        text: "hidden thought".into(),
                        signature: None,
                        wire: None,
                    },
                    ContentBlock::ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        arguments: json!({ "path": "src/lib.rs" }),
                        thought_signature: None,
                        wire: None,
                    },
                ],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::ToolResult {
                        call_id: "call_1".into(),
                        content: "fn main() {}".into(),
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        call_id: "call_2".into(),
                        content: "   ".into(),
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        call_id: "call_3".into(),
                        content: "permission denied".into(),
                        is_error: true,
                    },
                ],
            ),
        ];

        let params = build_recap_params(&messages, Some("session-1"), &TuiRecapConfig::default());

        assert_eq!(params.session_id.as_deref(), Some("session-1"));
        assert_eq!(params.reasoning_effort, Some(ReasoningEffort::Off));
        assert_eq!(params.max_tokens, Some(2_048));
        assert!(!params.prompt.contains("private chain of thought"));
        assert!(!params.prompt.contains("opaque-redacted-payload"));
        assert!(!params.prompt.contains("hidden thought"));
        assert!(params.prompt.contains("[attachment: image/png]"));
        assert!(params.prompt.contains("[tool call: read]"));
        assert!(params.prompt.contains("[tool result: fn main() {}]"));
        assert!(params.prompt.contains("[tool result]\n"));
        assert!(params.prompt.contains("[tool error: permission denied]"));

        let expected_truncated = format!("{}...", "é".repeat(MAX_RECAP_BLOCK_CHARS - 3));
        assert!(
            params.prompt.contains(&expected_truncated),
            "multibyte UTF-8 text should truncate on char boundary"
        );
        assert!(
            !params
                .prompt
                .contains(&"é".repeat(MAX_RECAP_BLOCK_CHARS + 1)),
            "truncated text must not exceed MAX_RECAP_BLOCK_CHARS"
        );
    }

    #[test]
    fn build_recap_params_enforces_prompt_char_budget_keeping_newest_messages() {
        let filler = "x".repeat(1_200);
        let messages: Vec<Message> = (0..20)
            .map(|i| Message::user(format!("msg-{i:02} {filler}")))
            .collect();

        let params = build_recap_params(&messages, None, &TuiRecapConfig::default());

        assert!(
            params.prompt.contains("msg-19"),
            "newest message must be kept"
        );
        assert!(
            !params.prompt.contains("msg-00"),
            "oldest messages exceeding MAX_RECAP_PROMPT_CHARS must be dropped"
        );
        assert!(
            params.prompt.chars().count() <= MAX_RECAP_PROMPT_CHARS + 100,
            "prompt length should stay bounded by MAX_RECAP_PROMPT_CHARS"
        );
    }

    #[tokio::test]
    async fn recap_params_clamp_reasoning_off_to_low_and_preserve_token_budget() {
        let params = build_recap_params(
            &[Message::user("Continue debugging the recap flow.")],
            Some("session-1"),
            &TuiRecapConfig::default(),
        );
        assert_eq!(params.reasoning_effort, Some(ReasoningEffort::Off));
        assert_eq!(params.max_tokens, Some(2_048));

        let wire = Arc::new(ScriptedWire::new(vec![text_turn("- Recap summary")]));
        let wire_dyn: Arc<dyn Wire> = wire.clone();
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "reasoning-only-model"
            name = "Reasoning Only"
            provider_wire = "google"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium", "high"]
        "#})
        .expect("valid test catalog");
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire_dyn),
            model: "reasoning-only-model".to_owned(),
            provider: Some("google".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(200_000),
            max_output_tokens: Some(32_768),
            reasoning_effort: Some(ReasoningEffort::High),
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        };
        let resolver = ConfigModelResolver::new(
            Arc::clone(&wire_dyn),
            Some("google".to_owned()),
            default_target,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            catalog,
        );

        let result = run_host_complete_cancellable(
            wire_dyn,
            "reasoning-only-model",
            &params,
            Some(&resolver),
            None,
        )
        .await
        .expect("recap completion should succeed");
        assert_eq!(result.content, "- Recap summary");

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(requests[0].max_output_tokens, Some(2_048));
    }
}
