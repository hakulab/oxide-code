//! Persisted session history replay over ACP session updates.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::tools::ToolRegistry;

use crate::permissions::format_tool_title;
use crate::session_worker::{
    InFlightToolCall, ToolCallStartInput, UpdateSink, publish_text_chunk, publish_tool_call_result,
    publish_user_content_chunk, publish_user_message_chunks, record_and_publish_tool_call_start,
};
use crate::updates::build_tool_result_updates;
use crate::writer::{OutboundWriter, WriteStatus};

pub(crate) async fn replay_session_history(
    writer: &OutboundWriter,
    session_id: &str,
    tools: &ToolRegistry,
    workdir: &Path,
    messages: &[Message],
) -> Result<WriteStatus> {
    let mut tool_calls: HashMap<String, InFlightToolCall> = HashMap::new();
    for message in messages {
        if replay_message(writer, session_id, tools, workdir, &mut tool_calls, message).await?
            == WriteStatus::Closed
        {
            return Ok(WriteStatus::Closed);
        }
    }
    Ok(WriteStatus::Written)
}

async fn replay_message(
    writer: &OutboundWriter,
    session_id: &str,
    tools: &ToolRegistry,
    workdir: &Path,
    tool_calls: &mut HashMap<String, InFlightToolCall>,
    message: &Message,
) -> Result<WriteStatus> {
    let sink = UpdateSink::Writer(writer);
    if message.role == Role::User
        && !message
            .display_content()
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    {
        return Ok(publish_user_message_chunks(sink, session_id, message).await);
    }
    let mut user_chunk_idx = 0usize;
    for block in message.display_content() {
        let status = match (message.role, block) {
            (Role::User, ContentBlock::Text { .. } | ContentBlock::Attachment { .. }) => {
                publish_user_content_chunk(
                    sink,
                    session_id,
                    block,
                    message.display_metadata(),
                    &mut user_chunk_idx,
                )
                .await
            }

            (
                Role::User,
                ContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                },
            ) => {
                let in_flight = tool_calls.remove(call_id);
                let title = in_flight
                    .as_ref()
                    .map_or_else(|| format_tool_title("tool", None), |t| t.title.clone());
                let update = build_tool_result_updates(
                    in_flight.as_ref().map(|t| &t.arguments),
                    content,
                    *is_error,
                    None,
                    workdir,
                );
                publish_tool_call_result(
                    sink, session_id, call_id, &title, content, *is_error, update,
                )
                .await
            }

            (Role::Assistant, ContentBlock::Text { text }) => {
                publish_text_chunk(sink, session_id, "agent_message_chunk", text).await
            }

            (Role::Assistant, ContentBlock::Reasoning { text, .. }) => {
                publish_text_chunk(sink, session_id, "agent_thought_chunk", text).await
            }

            (
                Role::Assistant,
                ContentBlock::ToolCall {
                    id: call_id,
                    name,
                    arguments,
                    ..
                },
            ) => {
                let summary = tools.display_summary(name, arguments);
                record_and_publish_tool_call_start(
                    sink,
                    session_id,
                    tools,
                    workdir,
                    tool_calls,
                    ToolCallStartInput {
                        call_id,
                        name,
                        summary: summary.as_deref(),
                        arguments: arguments.clone(),
                    },
                )
                .await
            }

            _ => WriteStatus::Written,
        };
        if status == WriteStatus::Closed {
            return Ok(WriteStatus::Closed);
        }
    }
    Ok(WriteStatus::Written)
}

#[cfg(test)]
mod tests {
    use ox_core::message::{
        AttachmentSource, BackgroundNotification, ContentBlock, Message, MessageDisplay,
        SubagentNotification, SubagentNotificationStatus,
    };
    use ox_core::tools::ToolRegistry;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::replay_session_history;
    use crate::writer::{OutboundWriter, WriteStatus};

    #[tokio::test]
    async fn replay_session_history_emits_append_and_background_notification_display() {
        let dir = TempDir::new().expect("tempdir");
        let (writer, mut rx, _closed) = OutboundWriter::channel();
        let tools = ToolRegistry::new();

        let notification = BackgroundNotification::Subagent(SubagentNotification {
            agent_name: "scout".to_owned(),
            description: "scan".to_owned(),
            status: SubagentNotificationStatus::Completed,
            summary: "found 3 files".to_owned(),
            detail: "full details".to_owned(),
        });
        let messages = vec![
            Message::user_blocks(vec![
                ContentBlock::Attachment {
                    media_type: "image/png".to_owned(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".to_owned(),
                    },
                },
                ContentBlock::Text {
                    text: "describe this image".to_owned(),
                },
            ]),
            Message::user("raw notification body").with_display(
                MessageDisplay::BackgroundNotifications {
                    notifications: vec![notification.clone()],
                },
            ),
        ];

        let status = replay_session_history(&writer, "s-replay", &tools, dir.path(), &messages)
            .await
            .expect("replay ok");
        assert_eq!(status, WriteStatus::Written);

        let mut frames = Vec::new();
        while let Ok(line) = rx.try_recv() {
            frames.push(serde_json::from_str::<Value>(&line).expect("json frame"));
        }

        assert_eq!(frames.len(), 3);
        let u0 = &frames[0]["params"]["update"];
        assert_eq!(u0["sessionUpdate"], json!("user_message_chunk"));
        assert_eq!(u0["content"]["type"], json!("image"));
        assert!(u0.get("append").is_none());
        assert!(u0.get("display").is_none());

        let u1 = &frames[1]["params"]["update"];
        assert_eq!(u1["sessionUpdate"], json!("user_message_chunk"));
        assert_eq!(
            u1["content"],
            json!({ "type": "text", "text": "describe this image" })
        );
        assert_eq!(u1["append"], json!(true));
        assert!(u1.get("display").is_none());

        let u2 = &frames[2]["params"]["update"];
        assert_eq!(u2["sessionUpdate"], json!("user_message_chunk"));
        assert_eq!(
            u2["content"],
            json!({ "type": "text", "text": "raw notification body" })
        );
        assert!(u2.get("append").is_none());
        assert_eq!(
            u2["display"],
            serde_json::to_value(MessageDisplay::BackgroundNotifications {
                notifications: vec![notification],
            })
            .expect("serialize display")
        );
    }
}
