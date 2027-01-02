//! Wire-neutral conversation messages, content blocks, and tool specifications.

use ox_protocol::plugin::TaskFinalState;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::compaction::CompactionMetadata;
use crate::config::ProviderWire;

pub use ox_protocol::plugin::ToolDefinition as ToolSpec;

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
        /// Optional provider-native citations or grounding metadata preserved verbatim for replay.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        citations: Vec<Value>,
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
        /// Provider wire that emitted this block, used to guard cross-provider replay.
        #[serde(skip_serializing_if = "Option::is_none")]
        wire: Option<ProviderWire>,
    },
    /// Opaque or redacted reasoning payload preserved verbatim for multi-turn replay.
    RedactedReasoning {
        /// Provider-specific opaque payload.
        data: String,
        /// Provider wire that emitted this block, used to guard cross-provider replay.
        #[serde(skip_serializing_if = "Option::is_none")]
        wire: Option<ProviderWire>,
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
        /// Provider wire that emitted `thought_signature`, used to guard cross-provider replay.
        #[serde(skip_serializing_if = "Option::is_none")]
        wire: Option<ProviderWire>,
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
    /// A provider-native server-side tool invocation executed by the model provider.
    ServerToolUse {
        /// Unique identifier for correlating the matching [`ContentBlock::ServerToolResult`].
        id: String,
        /// Name of the provider-native server tool.
        name: String,
        /// JSON input arguments passed to the server tool.
        input: Value,
        /// Provider wire that emitted this block, used to guard cross-provider replay.
        #[serde(skip_serializing_if = "Option::is_none")]
        wire: Option<ProviderWire>,
        /// Additional provider-specific wire fields preserved verbatim for multi-turn replay.
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        extra: Map<String, Value>,
    },
    /// The provider-supplied result of a [`ContentBlock::ServerToolUse`].
    ServerToolResult {
        /// Identifier of the originating [`ContentBlock::ServerToolUse`].
        tool_use_id: String,
        /// Provider-native JSON result payload preserved verbatim for multi-turn replay.
        content: Value,
        /// Whether the server tool invocation reported an error.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        /// Provider wire that emitted this block, used to guard cross-provider replay.
        #[serde(skip_serializing_if = "Option::is_none")]
        wire: Option<ProviderWire>,
        /// Additional provider-specific wire fields preserved verbatim for multi-turn replay.
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        extra: Map<String, Value>,
    },
}

impl ContentBlock {
    /// Creates a plain [`ContentBlock::Text`] with no attached citations.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            citations: Vec::new(),
        }
    }
}

/// Extracts a concise single-line summary from a server-tool `input` payload (for example a
/// search query or URL) without dumping raw JSON.
#[must_use]
pub fn format_server_tool_summary(input: &Value) -> Option<String> {
    if let Some(query) = input
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(query.to_owned());
    }
    if let Some(url) = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(url.to_owned());
    }
    if let Some(queries) = input.get("queries").and_then(Value::as_array) {
        let joined: Vec<&str> = queries
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(3)
            .collect();
        if !joined.is_empty() {
            return Some(joined.join(", "));
        }
    }
    if let Some(action) = input.get("action")
        && let Some(summary) = format_server_tool_summary(action)
    {
        return Some(summary);
    }
    None
}

/// Formats a provider-native server-tool result payload into a concise human-readable summary
/// without dumping raw JSON blobs.
#[must_use]
pub fn format_server_tool_result(content: &Value, is_error: bool) -> String {
    if is_error {
        if let Some(msg) = content
            .get("error_code")
            .or_else(|| content.get("message"))
            .or_else(|| content.get("error"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("server tool error: {msg}");
        }
        return "server tool error".to_owned();
    }

    if let Some(items) = content.as_array() {
        let mut lines = Vec::new();
        for item in items.iter().take(8) {
            if let Some(line) = format_result_item(item) {
                lines.push(line);
            }
        }
        if !lines.is_empty() {
            if items.len() > lines.len() {
                let remaining = items.len() - lines.len();
                lines.push(format!("... (+{remaining} more)"));
            }
            return lines.join("\n");
        }
        let count = items.len();
        return format!("{count} result(s)");
    }

    if let Some(chunks) = content.get("grounding_chunks").and_then(Value::as_array) {
        let lines: Vec<String> = chunks
            .iter()
            .take(8)
            .filter_map(format_result_item)
            .collect();
        if !lines.is_empty() {
            return lines.join("\n");
        }
    }

    if let Some(line) = format_result_item(content) {
        return line;
    }

    if let Some(status) = content
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return status.to_owned();
    }

    if let Some(text) = content.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return text.to_owned();
    }

    "completed".to_owned()
}

fn format_result_item(item: &Value) -> Option<String> {
    let url = item
        .get("url")
        .or_else(|| item.get("uri"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (title, url) {
        (Some(title), Some(url)) => Some(format!("- {title} ({url})")),
        (None, Some(url)) => Some(format!("- {url}")),
        (Some(title), None) => Some(format!("- {title}")),
        (None, None) => None,
    }
}

/// Renders assistant `text` followed by a deduplicated Markdown `Sources:` footer when
/// `citations` contains displayable entries.
#[must_use]
pub fn render_text_with_citations(text: &str, citations: &[Value]) -> String {
    match format_citations_footer(citations) {
        Some(footer) if text.is_empty() => footer,
        Some(footer) => format!("{text}\n\n{footer}"),
        None => text.to_owned(),
    }
}

/// Formats a deduplicated Markdown sources footer for `citations`, returning `None` when no
/// displayable citations are present.
#[must_use]
pub fn format_citations_footer(citations: &[Value]) -> Option<String> {
    let mut entries = Vec::new();
    for citation in citations {
        if let Some(formatted) = format_citation_entry(citation)
            && !entries.contains(&formatted)
        {
            entries.push(formatted);
        }
    }
    if entries.is_empty() {
        return None;
    }
    let lines: Vec<String> = entries
        .into_iter()
        .map(|entry| format!("- {entry}"))
        .collect();
    let body = lines.join("\n");
    Some(format!("Sources:\n{body}"))
}

fn format_citation_entry(citation: &Value) -> Option<String> {
    let url = citation
        .get("url")
        .or_else(|| citation.get("uri"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = citation
        .get("title")
        .or_else(|| citation.get("document_title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (title, url) {
        (Some(title), Some(url)) => Some(format!("[{title}]({url})")),
        (None, Some(url)) => Some(url.to_owned()),
        (Some(title), None) => Some(title.to_owned()),
        (None, None) => None,
    }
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
    /// Host-tracked context tags introduced by this message (never serialized onto provider wires).
    #[serde(skip)]
    pub context_tags: Vec<String>,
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
            context_tags: Vec::new(),
            compaction: None,
            display: None,
        }
    }

    /// Attaches host-tracked context tags introduced by this message.
    #[must_use]
    pub fn with_context_tags(mut self, context_tags: Vec<String>) -> Self {
        self.context_tags = context_tags;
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
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    /// Creates a user message from ordered content blocks, omitting empty text blocks.
    pub fn user_blocks(mut content: Vec<ContentBlock>) -> Self {
        content.retain(|block| {
            !matches!(
                block,
                ContentBlock::Text { text, citations } if text.is_empty() && citations.is_empty()
            )
        });
        Self::new(Role::User, content)
    }

    /// Creates a user message containing optional prompt text and attachment blocks.
    pub fn user_with_attachments(text: impl Into<String>, attachments: Vec<ContentBlock>) -> Self {
        let text = text.into();
        if text.is_empty() {
            return Self::user_blocks(attachments);
        }
        let mut content = Vec::with_capacity(1 + attachments.len());
        content.push(ContentBlock::text(text));
        content.extend(attachments);
        Self::user_blocks(content)
    }

    /// Creates an assistant message containing a single text block.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, vec![ContentBlock::text(text)])
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;

    use super::*;

    #[test]
    fn format_server_tool_summary_cases() {
        let cases = [
            (
                "query",
                json!({ "query": "  rust serde  " }),
                Some("rust serde"),
            ),
            (
                "url",
                json!({ "url": "https://example.com" }),
                Some("https://example.com"),
            ),
            (
                "queries capped at three",
                json!({ "queries": [" alpha ", "", "beta", "gamma", "delta"] }),
                Some("alpha, beta, gamma"),
            ),
            (
                "nested action",
                json!({ "action": { "query": "nested lookup" } }),
                Some("nested lookup"),
            ),
            (
                "blank query falls through to url",
                json!({ "query": "   ", "url": "https://example.com/a" }),
                Some("https://example.com/a"),
            ),
            ("empty object", json!({}), None),
        ];

        for (label, input, expected) in cases {
            assert_eq!(
                format_server_tool_summary(&input).as_deref(),
                expected,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn format_server_tool_result_cases() {
        let overflow_items: Vec<Value> = (1..=10)
            .map(|i| json!({ "title": format!("Item {i}"), "url": format!("https://example.com/{i}") }))
            .collect();
        let expected_overflow = [
            "- Item 1 (https://example.com/1)",
            "- Item 2 (https://example.com/2)",
            "- Item 3 (https://example.com/3)",
            "- Item 4 (https://example.com/4)",
            "- Item 5 (https://example.com/5)",
            "- Item 6 (https://example.com/6)",
            "- Item 7 (https://example.com/7)",
            "- Item 8 (https://example.com/8)",
            "... (+2 more)",
        ]
        .join("\n");

        let cases = [
            (
                "error_code preferred",
                json!({ "error_code": "rate_limited", "message": "ignored" }),
                true,
                "server tool error: rate_limited".to_owned(),
            ),
            (
                "error message fallback",
                json!({ "message": "timed out" }),
                true,
                "server tool error: timed out".to_owned(),
            ),
            (
                "error bare fallback",
                json!({}),
                true,
                "server tool error".to_owned(),
            ),
            (
                "array of mixed items",
                json!([
                    { "title": "Docs", "url": "https://example.com/docs" },
                    { "uri": "https://example.com/raw" },
                    { "title": "Title Only" }
                ]),
                false,
                indoc! {"
                    - Docs (https://example.com/docs)
                    - https://example.com/raw
                    - Title Only"
                }
                .to_owned(),
            ),
            (
                "array overflow suffix",
                Value::Array(overflow_items),
                false,
                expected_overflow,
            ),
            (
                "array without displayable items",
                json!([{ "id": 1 }, { "id": 2 }]),
                false,
                "2 result(s)".to_owned(),
            ),
            (
                "grounding_chunks",
                json!({ "grounding_chunks": [{ "title": "Guide", "uri": "https://example.com/g" }] }),
                false,
                "- Guide (https://example.com/g)".to_owned(),
            ),
            (
                "single item object",
                json!({ "title": "Single", "url": "https://example.com/s" }),
                false,
                "- Single (https://example.com/s)".to_owned(),
            ),
            (
                "status string",
                json!({ "status": "ok" }),
                false,
                "ok".to_owned(),
            ),
            ("plain text", json!("  done  "), false, "done".to_owned()),
            (
                "unknown payload fallback",
                json!({ "count": 3 }),
                false,
                "completed".to_owned(),
            ),
        ];

        for (label, content, is_error, expected) in cases {
            assert_eq!(
                format_server_tool_result(&content, is_error),
                expected,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn render_text_with_citations_and_footer_cases() {
        let dup_citations = vec![
            json!({ "title": "One", "url": "https://example.com/1" }),
            json!({ "title": "One", "url": "https://example.com/1" }),
            json!({ "title": "", "url": "" }),
            json!({ "url": "https://example.com/2" }),
        ];
        let expected_footer = indoc! {"
            Sources:
            - [One](https://example.com/1)
            - https://example.com/2"
        };

        assert_eq!(format_citations_footer(&[]), None);
        assert_eq!(format_citations_footer(&[json!({ "title": "  " })]), None);
        assert_eq!(
            format_citations_footer(&dup_citations).as_deref(),
            Some(expected_footer)
        );

        let render_cases = [
            (
                "text without citations",
                "Answer",
                &[][..],
                "Answer".to_owned(),
            ),
            (
                "text with citations",
                "Answer",
                dup_citations.as_slice(),
                format!("Answer\n\n{expected_footer}"),
            ),
            (
                "empty text with citations",
                "",
                dup_citations.as_slice(),
                expected_footer.to_owned(),
            ),
        ];

        for (label, text, citations, expected) in render_cases {
            assert_eq!(
                render_text_with_citations(text, citations),
                expected,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn format_citation_entry_cases() {
        let cases = [
            (
                "title and url",
                json!({ "title": "Spec", "url": "https://example.com/spec" }),
                Some("[Spec](https://example.com/spec)"),
            ),
            (
                "document_title and uri",
                json!({ "document_title": "Handbook", "uri": "https://example.com/hb" }),
                Some("[Handbook](https://example.com/hb)"),
            ),
            (
                "url only",
                json!({ "url": "https://example.com/only" }),
                Some("https://example.com/only"),
            ),
            (
                "title only",
                json!({ "title": "Local Note" }),
                Some("Local Note"),
            ),
            ("blank fields", json!({ "title": "   ", "url": "" }), None),
        ];

        for (label, citation, expected) in cases {
            assert_eq!(
                format_citation_entry(&citation).as_deref(),
                expected,
                "case `{label}`"
            );
        }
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
            ContentBlock::text(""),
            ContentBlock::text("Compare "),
            attachment.clone(),
            ContentBlock::text(""),
            ContentBlock::text(" with the logs."),
        ]);

        assert_eq!(msg.role, Role::User);
        assert_eq!(
            msg.content,
            vec![
                ContentBlock::text("Compare "),
                attachment,
                ContentBlock::text(" with the logs."),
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
            vec![ContentBlock::text("Describe this"), attachment.clone()]
        );

        let without_text = Message::user_with_attachments("", vec![attachment.clone()]);
        assert_eq!(without_text.role, Role::User);
        assert_eq!(without_text.content, vec![attachment]);
    }

    #[test]
    fn context_tags_is_omitted_from_wire_json() {
        let msg = Message::user("check this")
            .with_context_tags(vec!["skill:rust".into(), "skill:sql".into()]);

        let value = serde_json::to_value(&msg).unwrap();

        assert!(value.get("context_tags").is_none());
        let decoded: Message = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.context_tags, Vec::<String>::new());
    }

    #[test]
    fn display_is_omitted_from_wire_json_and_overrides_display_content() {
        let raw_blocks = vec![ContentBlock::text("please $review this")];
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
}
