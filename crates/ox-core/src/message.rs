//! Wire-neutral conversation messages, content blocks, and tool specifications.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Participant role in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// End-user turn or tool result carrier.
    User,
    /// Model-generated turn.
    Assistant,
}

/// A single structured block inside a [`Message`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text content.
    Text {
        /// Text body.
        text: String,
    },
    /// Model reasoning text with an optional provider-specific replay signature.
    Reasoning {
        /// Human-readable reasoning text.
        text: String,
        /// Optional opaque signature required to replay reasoning on subsequent turns.
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Opaque or redacted reasoning payload preserved verbatim for multi-turn replay.
    RedactedReasoning {
        /// Provider-specific opaque payload.
        data: String,
    },
    /// A tool invocation requested by the model.
    ToolCall {
        /// Unique identifier for correlating the matching [`ContentBlock::ToolResult`].
        id: String,
        /// Name of the tool to invoke.
        name: String,
        /// JSON arguments passed to the tool.
        arguments: Value,
        /// Optional opaque signature required to replay the tool call on subsequent turns.
        #[serde(skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    /// The result of executing a [`ContentBlock::ToolCall`].
    ToolResult {
        /// Identifier of the originating [`ContentBlock::ToolCall`].
        call_id: String,
        /// Serialized textual output from the tool.
        content: String,
        /// Whether the tool execution failed.
        #[serde(default)]
        is_error: bool,
    },
}

/// A single conversation turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Speaker of this message.
    pub role: Role,
    /// Ordered content blocks comprising the message.
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// Creates a user message containing a single text block.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// Creates an assistant message containing a single text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }
}

/// Wire-neutral declaration of a tool exposed to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Unique tool name.
    pub name: String,
    /// Natural-language description of what the tool does.
    pub description: String,
    /// JSON Schema describing the tool's input object.
    pub input_schema: Value,
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn message_round_trip_json() {
        let msg = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    text: "checking inputs".into(),
                    signature: Some("sig-123".into()),
                },
                ContentBlock::RedactedReasoning {
                    data: "opaque-blob".into(),
                },
                ContentBlock::Text {
                    text: "Calling tool.".into(),
                },
                ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "Cargo.toml"}),
                    thought_signature: Some("sig-call".into()),
                },
            ],
        };

        let json = serde_json::to_string_pretty(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn message_constructors_set_role_and_text() {
        let user = Message::user("hello");
        assert_eq!(user.role, Role::User);
        assert_eq!(
            user.content,
            vec![ContentBlock::Text {
                text: "hello".into(),
            }]
        );

        let assistant = Message::assistant("world");
        assert_eq!(assistant.role, Role::Assistant);
        assert_eq!(
            assistant.content,
            vec![ContentBlock::Text {
                text: "world".into(),
            }]
        );
    }

    #[test]
    fn tool_spec_deserializes_from_json() {
        let raw = indoc! {r#"
            {
              "name": "list_files",
              "description": "List files in a directory.",
              "input_schema": {
                "type": "object",
                "properties": {
                  "path": { "type": "string" }
                },
                "required": ["path"]
              }
            }
        "#};

        let spec: ToolSpec = serde_json::from_str(raw).unwrap();
        assert_eq!(spec.name, "list_files");
        assert_eq!(spec.input_schema["required"][0], "path");
    }
}
