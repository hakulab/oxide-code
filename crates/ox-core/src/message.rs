//! Wire-neutral conversation messages, content blocks, and tool specifications.

use ox_protocol::plugin::TaskFinalState;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ox_protocol::plugin::ToolDefinition as ToolSpec;

use crate::compaction::CompactionMetadata;

/// Participant role in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// End-user turn or tool result carrier.
    User,
    /// Model-generated turn.
    Assistant,
}

/// Storage representation for a [`ContentBlock::Attachment`] payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachmentSource {
    /// Inline base64-encoded payload.
    Base64 {
        /// Standard base64-encoded bytes.
        data: String,
    },
    /// Content-addressed reference to a blob stored in [`crate::session::SessionStore`].
    BlobRef {
        /// Lowercase hex SHA-256 digest of the raw bytes.
        sha256: String,
        /// Raw payload size in bytes.
        size_bytes: u64,
    },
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
    /// Binary or document attachment supplied in a message.
    Attachment {
        /// MIME media type (for example `image/png` or `application/pdf`).
        media_type: String,
        /// Optional original filename.
        #[serde(skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        /// Inline or content-addressed payload source.
        source: AttachmentSource,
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
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

/// Completion outcome of a background subagent notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentNotificationStatus {
    /// Subagent completed its turn normally.
    Completed,
    /// Subagent terminated with an error.
    Failed,
}

impl SubagentNotificationStatus {
    /// Returns the lowercase status label (`"completed"` or `"failed"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// Structured display metadata for a background subagent completion or failure notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentNotification {
    /// Name of the background subagent that produced the notification.
    pub agent_name: String,
    /// Short task description assigned to the subagent.
    pub description: String,
    /// Terminal outcome of the subagent run.
    pub status: SubagentNotificationStatus,
    /// Concise single-line summary shown in collapsed transcript rows.
    pub summary: String,
    /// Full completion output or error detail shown when expanded.
    pub detail: String,
}

/// Display metadata for a background plugin task's final status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTaskNotification {
    /// Plugin-scoped task identifier.
    pub task_id: String,
    /// Task category reported by the plugin (for example `"shell"`).
    pub kind: String,
    /// Human-readable task label (for example the command string).
    pub label: String,
    /// Terminal outcome of the background task.
    pub status: TaskFinalState,
    /// Optional process exit code when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Elapsed runtime in milliseconds when observed by the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Full summary or error detail shown when expanded.
    pub detail: String,
    /// Optional path to the task's captured output log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

impl BackgroundTaskNotification {
    /// Formats the outcome with a process exit code when a failed task supplied one.
    #[must_use]
    pub fn status_label(&self) -> String {
        match (self.status, self.exit_code) {
            (TaskFinalState::Completed, _) => "completed".to_owned(),
            (TaskFinalState::Failed, Some(code)) => format!("exit {code}"),
            (TaskFinalState::Failed, None) => "failed".to_owned(),
            (TaskFinalState::Cancelled, _) => "cancelled".to_owned(),
        }
    }
}

/// Unified structured display metadata for a background subagent or plugin task notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum BackgroundNotification {
    /// Notification emitted by a background subagent.
    Subagent(SubagentNotification),
    /// Notification emitted by a background plugin task.
    Task(BackgroundTaskNotification),
}

/// Host-tracked display metadata for rendering a [`Message`] in frontends without altering the
/// wire content sent to model providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageDisplay {
    /// Raw user prompt blocks preserved before inline skill expansion.
    UserPrompt {
        /// Unexpanded content blocks as entered by the user.
        content: Vec<ContentBlock>,
    },
    /// Unified background subagent and plugin task notifications.
    BackgroundNotifications {
        /// Ordered background notifications carried by this message.
        notifications: Vec<BackgroundNotification>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum MessageDisplayWire {
    UserPrompt {
        content: Vec<ContentBlock>,
    },
    BackgroundNotifications {
        notifications: Vec<BackgroundNotification>,
    },
    /// Legacy tag persisted before background subagent and task notifications were unified.
    SubagentNotifications {
        notifications: Vec<SubagentNotification>,
    },
}

impl<'de> Deserialize<'de> for MessageDisplay {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = MessageDisplayWire::deserialize(deserializer)?;
        Ok(match wire {
            MessageDisplayWire::UserPrompt { content } => Self::UserPrompt { content },
            MessageDisplayWire::BackgroundNotifications { notifications } => {
                Self::BackgroundNotifications { notifications }
            }
            MessageDisplayWire::SubagentNotifications { notifications } => {
                Self::BackgroundNotifications {
                    notifications: notifications
                        .into_iter()
                        .map(BackgroundNotification::Subagent)
                        .collect(),
                }
            }
        })
    }
}

impl MessageDisplay {
    /// Returns the raw user prompt blocks when this display metadata is [`Self::UserPrompt`].
    #[must_use]
    pub fn as_user_prompt(&self) -> Option<&[ContentBlock]> {
        match self {
            Self::UserPrompt { content } => Some(content),
            Self::BackgroundNotifications { .. } => None,
        }
    }

    /// Consumes this metadata and returns its raw user prompt blocks for [`Self::UserPrompt`].
    #[must_use]
    pub fn into_user_prompt(self) -> Option<Vec<ContentBlock>> {
        match self {
            Self::UserPrompt { content } => Some(content),
            Self::BackgroundNotifications { .. } => None,
        }
    }
}

/// A single conversation turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Speaker of this message.
    pub role: Role,
    /// Ordered content blocks comprising the message.
    pub content: Vec<ContentBlock>,
    /// Host-tracked skill names loaded into this message (never serialized onto provider wires).
    #[serde(skip)]
    pub loaded_skills: Vec<String>,
    /// Host-tracked compaction metadata when this message is a compaction summary (never
    /// serialized onto provider wires).
    #[serde(skip)]
    pub compaction: Option<Box<CompactionMetadata>>,
    /// Host-tracked display metadata for rendering this message (omitted from provider wires).
    #[serde(skip)]
    pub display: Option<Box<MessageDisplay>>,
}

impl Message {
    /// Creates a message with the given `role`, `content`, and no host-tracked metadata.
    #[must_use]
    pub const fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self {
            role,
            content,
            loaded_skills: Vec::new(),
            compaction: None,
            display: None,
        }
    }

    /// Attaches host-tracked skill names loaded into this message.
    #[must_use]
    pub fn with_loaded_skills(mut self, loaded_skills: Vec<String>) -> Self {
        self.loaded_skills = loaded_skills;
        self
    }

    /// Attaches host-tracked compaction metadata to this message.
    #[must_use]
    pub fn with_compaction(mut self, compaction: CompactionMetadata) -> Self {
        self.compaction = Some(Box::new(compaction));
        self
    }

    /// Returns the host-tracked compaction metadata when this message is a compaction summary.
    #[must_use]
    pub fn compaction_metadata(&self) -> Option<&CompactionMetadata> {
        self.compaction.as_deref()
    }

    /// Attaches host-tracked display metadata to this message.
    #[must_use]
    pub fn with_display(mut self, display: MessageDisplay) -> Self {
        self.display = Some(Box::new(display));
        self
    }

    /// Returns the host-tracked display metadata attached to this message, if any.
    #[must_use]
    pub fn display_metadata(&self) -> Option<&MessageDisplay> {
        self.display.as_deref()
    }

    /// Returns the user-facing content blocks for rendering or editing this message, falling back
    /// to [`Self::content`] when no [`MessageDisplay::UserPrompt`] override is present.
    #[must_use]
    pub fn display_content(&self) -> &[ContentBlock] {
        self.display
            .as_deref()
            .and_then(MessageDisplay::as_user_prompt)
            .unwrap_or(&self.content)
    }

    /// Consumes this message and returns its user-facing content blocks, falling back to
    /// [`Self::content`] when no [`MessageDisplay::UserPrompt`] override is present.
    #[must_use]
    pub fn into_display_content(self) -> Vec<ContentBlock> {
        self.display
            .and_then(|display| display.into_user_prompt())
            .unwrap_or(self.content)
    }

    /// Creates a user message containing a single text block.
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::Text { text: text.into() }])
    }

    /// Creates a user message from ordered content blocks, omitting empty text blocks.
    pub fn user_blocks(mut content: Vec<ContentBlock>) -> Self {
        content.retain(|block| !matches!(block, ContentBlock::Text { text } if text.is_empty()));
        Self::new(Role::User, content)
    }

    /// Creates a user message containing optional prompt text and attachment blocks.
    pub fn user_with_attachments(text: impl Into<String>, attachments: Vec<ContentBlock>) -> Self {
        let text = text.into();
        if text.is_empty() {
            return Self::user_blocks(attachments);
        }
        let mut content = Vec::with_capacity(1 + attachments.len());
        content.push(ContentBlock::Text { text });
        content.extend(attachments);
        Self::user_blocks(content)
    }

    /// Creates an assistant message containing a single text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(
            Role::Assistant,
            vec![ContentBlock::Text { text: text.into() }],
        )
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn message_round_trip_json() {
        let msg = Message::new(
            Role::Assistant,
            vec![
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
        );

        let json = serde_json::to_string_pretty(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn attachment_blocks_round_trip_json() {
        let base64_block = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("diagram.png".into()),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        };
        let blob_ref_block = ContentBlock::Attachment {
            media_type: "application/pdf".into(),
            filename: None,
            source: AttachmentSource::BlobRef {
                sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
                size_bytes: 5,
            },
        };

        let msg = Message::new(Role::User, vec![base64_block, blob_ref_block]);

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"attachment""#));
        assert!(json.contains(r#""kind":"base64""#));
        assert!(json.contains(r#""kind":"blob_ref""#));
        assert!(!json.contains(r#""filename":null"#));

        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn user_blocks_preserves_interleaved_order_and_omits_empty_text() {
        let attachment = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("diagram.png".into()),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        };

        let msg = Message::user_blocks(vec![
            ContentBlock::Text {
                text: String::new(),
            },
            ContentBlock::Text {
                text: "Compare ".into(),
            },
            attachment.clone(),
            ContentBlock::Text {
                text: String::new(),
            },
            ContentBlock::Text {
                text: " with the logs.".into(),
            },
        ]);

        assert_eq!(msg.role, Role::User);
        assert_eq!(
            msg.content,
            vec![
                ContentBlock::Text {
                    text: "Compare ".into(),
                },
                attachment,
                ContentBlock::Text {
                    text: " with the logs.".into(),
                },
            ]
        );
    }

    #[test]
    fn user_with_attachments_omits_empty_text_block() {
        let attachment = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("shot.png".into()),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        };

        let with_text = Message::user_with_attachments("Describe this", vec![attachment.clone()]);
        assert_eq!(with_text.role, Role::User);
        assert_eq!(
            with_text.content,
            vec![
                ContentBlock::Text {
                    text: "Describe this".into(),
                },
                attachment.clone(),
            ]
        );

        let without_text = Message::user_with_attachments("", vec![attachment.clone()]);
        assert_eq!(without_text.role, Role::User);
        assert_eq!(without_text.content, vec![attachment]);
    }

    #[test]
    fn loaded_skills_is_omitted_from_wire_json() {
        let msg = Message::user("check this").with_loaded_skills(vec!["rust".into(), "sql".into()]);

        let value = serde_json::to_value(&msg).unwrap();

        assert!(value.get("loaded_skills").is_none());
        let decoded: Message = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.loaded_skills, Vec::<String>::new());
    }

    #[test]
    fn display_is_omitted_from_wire_json_and_overrides_display_content() {
        let raw_blocks = vec![ContentBlock::Text {
            text: "please $review this".into(),
        }];
        let msg = Message::user("<skill name=\"review\">\nBody\n</skill>\n\nplease $review this")
            .with_display(MessageDisplay::UserPrompt {
                content: raw_blocks.clone(),
            });

        let value = serde_json::to_value(&msg).unwrap();
        assert!(value.get("display").is_none());
        let decoded: Message = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.display, None);
        assert_eq!(decoded.display_content(), decoded.content.as_slice());

        assert_eq!(
            msg.display_metadata(),
            Some(&MessageDisplay::UserPrompt {
                content: raw_blocks.clone(),
            })
        );
        assert_eq!(msg.display_content(), raw_blocks.as_slice());
        assert_eq!(msg.into_display_content(), raw_blocks);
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
        assert!(!spec.deferred);
        assert!(!spec.read_only);
        assert_eq!(spec.display_arg, None);

        let serialized = serde_json::to_string(&spec).unwrap();
        assert!(!serialized.contains("deferred"));
        assert!(!serialized.contains("read_only"));
        assert!(!serialized.contains("display_arg"));

        let deferred_spec = ToolSpec {
            deferred: true,
            read_only: true,
            display_arg: Some("path".into()),
            ..spec
        };
        let deferred_json = serde_json::to_string(&deferred_spec).unwrap();
        assert!(deferred_json.contains(r#""deferred":true"#));
        assert!(deferred_json.contains(r#""read_only":true"#));
        assert!(deferred_json.contains(r#""display_arg":"path""#));
        let round_tripped: ToolSpec = serde_json::from_str(&deferred_json).unwrap();
        assert!(round_tripped.deferred);
        assert!(round_tripped.read_only);
        assert_eq!(round_tripped.display_arg.as_deref(), Some("path"));
    }
}
