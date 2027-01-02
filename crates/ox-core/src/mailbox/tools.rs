//! Built-in tools exposing [`AgentMailbox`] operations to peer agents.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::AgentMailbox;
use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Tool name registered by [`SendMessageTool`].
pub const SEND_MESSAGE_TOOL_NAME: &str = "send_message";

/// Tool name registered by [`ListPeersTool`].
pub const LIST_PEERS_TOOL_NAME: &str = "list_peers";

/// Recipient sentinel accepted by [`SendMessageTool`] to broadcast to all other registered peers.
pub const BROADCAST_RECIPIENT: &str = "*";

/// Built-in tool that sends a direct or broadcast message through a shared [`AgentMailbox`].
pub struct SendMessageTool {
    mailbox: Arc<AgentMailbox>,
    sender_id: String,
}

impl SendMessageTool {
    /// Creates a [`SendMessageTool`] sending messages on behalf of `sender_id`.
    pub fn new(mailbox: Arc<AgentMailbox>, sender_id: impl Into<String>) -> Self {
        Self {
            mailbox,
            sender_id: sender_id.into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageArgs {
    to: String,
    body: String,
}

#[async_trait]
impl Tool for SendMessageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: SEND_MESSAGE_TOOL_NAME.to_owned(),
            description: r#"Send a message to an in-process peer agent or another running ox session (`session:<id>`), or use "*" to broadcast to all other in-process peers."#.to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": r#"Recipient peer name (`<teammate>` or `session:<id>`), or "*" to broadcast to all other in-process peers."#
                    },
                    "body": {
                        "type": "string",
                        "description": "Message body to deliver."
                    }
                },
                "required": ["to", "body"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("to".to_owned()),
        }
    }

    async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: SendMessageArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        let to = parsed.to.trim();
        if to.is_empty() {
            return Err(ToolError::InvalidArgs(
                "recipient `to` must not be empty".to_owned(),
            ));
        }

        if parsed.body.trim().is_empty() {
            return Err(ToolError::InvalidArgs(
                "message body must not be empty".to_owned(),
            ));
        }

        match self
            .mailbox
            .send_any(&self.sender_id, to, parsed.body)
            .await
        {
            Ok(sent) if to == BROADCAST_RECIPIENT => {
                if sent.is_empty() {
                    return Ok(ToolOutput::ok(
                        "No other peers registered to receive broadcast.",
                    ));
                }
                let count = sent.len();
                let recipients = sent
                    .iter()
                    .map(|msg| msg.to.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Ok(ToolOutput::ok(format!(
                    "Broadcast message to {count} peer(s): {recipients}"
                )))
            }
            Ok(sent) => {
                let msg = &sent[0];
                let id = msg.id;
                let recipient = &msg.to;
                Ok(ToolOutput::ok(format!(
                    "Sent message #{id} to `{recipient}`."
                )))
            }
            Err(err) => Ok(ToolOutput::error(err.to_string())),
        }
    }
}

/// Built-in tool that lists all peer agents registered in a shared [`AgentMailbox`].
pub struct ListPeersTool {
    mailbox: Arc<AgentMailbox>,
}

impl ListPeersTool {
    /// Creates a [`ListPeersTool`] reading registered peers from `mailbox`.
    pub fn new(mailbox: Arc<AgentMailbox>) -> Self {
        Self { mailbox }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPeersArgs {}

#[async_trait]
impl Tool for ListPeersTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: LIST_PEERS_TOOL_NAME.to_owned(),
            description: "List registered in-process peer agents and other live ox sessions."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            deferred: false,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        if !args.is_null() {
            _ = serde_json::from_value::<ListPeersArgs>(args)
                .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        }

        let peer_list = self.mailbox.list_all_peers().await;
        if peer_list.local.is_empty() && peer_list.sessions.is_empty() {
            return Ok(ToolOutput::ok("No peers registered."));
        }
        let mut lines = Vec::with_capacity(peer_list.local.len() + peer_list.sessions.len());
        lines.extend(peer_list.local);
        for session in peer_list.sessions {
            let details = super::format_peer_details(
                session.repo_name(),
                &session.cwd,
                session.pid,
                session.title.as_deref(),
            );
            let peer_id = session.peer_id();
            lines.push(format!("{peer_id} ({details})"));
        }
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}
