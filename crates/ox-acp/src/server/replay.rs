//! Persisted session history replay over ACP session updates.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::tools::ToolRegistry;
use serde_json::json;

use crate::permissions::format_tool_title;
use crate::session_worker::{
    InFlightToolCall, ToolCallStartInput, UpdateSink, encode_user_attachment_content,
    publish_text_chunk, publish_tool_call_result, record_and_publish_tool_call_start,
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
    let sink = UpdateSink::Writer(writer);
    let mut tool_calls: HashMap<String, InFlightToolCall> = HashMap::new();
    for message in messages {
        for block in message.display_content() {
            let status = match (message.role, block) {
                (Role::User, ContentBlock::Text { text }) => {
                    publish_text_chunk(sink, session_id, "user_message_chunk", text).await
                }

                (
                    Role::User,
                    ContentBlock::Attachment {
                        media_type,
                        filename,
                        source,
                    },
                ) => {
                    replay_user_attachment(
                        writer,
                        session_id,
                        media_type,
                        filename.as_deref(),
                        source,
                    )
                    .await?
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
                        &mut tool_calls,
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
    }
    Ok(WriteStatus::Written)
}

async fn replay_user_attachment(
    writer: &OutboundWriter,
    session_id: &str,
    media_type: &str,
    filename: Option<&str>,
    source: &AttachmentSource,
) -> Result<WriteStatus> {
    let Some(content) = encode_user_attachment_content(media_type, filename, source) else {
        return Ok(WriteStatus::Written);
    };
    writer
        .send_session_update(
            session_id,
            json!({
                "sessionUpdate": "user_message_chunk",
                "content": content,
            }),
        )
        .await
}
