//! ACP turn execution, steering, mode/config updates, and cancellation handlers.

use std::future::Future;

use anyhow::Result;
use ox_core::agent::SteeringMode;
use ox_core::message::{Message, Role};
use ox_jsonrpc::RpcError;
use serde_json::{Value, json};
use tokio::io::AsyncRead;

use super::protocol::{
    SessionCancelParams, SessionPromptParams, SessionSetConfigOptionParams, SessionSetModeParams,
    SessionSteeringParams,
};
use super::{CANCEL_REQUEST_UNDERSCORE_METHOD, Server};
use crate::session_worker::{QueuedPrompt, SessionCommand};
use crate::{AcpSession, AcpSessionRequest};

impl<R, F, Fut> Server<R, F>
where
    R: AsyncRead + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    pub(super) async fn handle_session_set_mode(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionSetModeParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::SetMode {
            id: id.clone(),
            mode_id: parsed.mode_id,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    pub(super) async fn handle_session_set_config_option(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionSetConfigOptionParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::SetConfigOption {
            id: id.clone(),
            config_id: parsed.config_id,
            value: parsed.value,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    pub(super) async fn handle_session_prompt(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionPromptParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        if !self.sessions.contains_key(&parsed.session_id) {
            let session_id = &parsed.session_id;
            _ = self
                .writer
                .send_error(
                    id,
                    RpcError::invalid_params(format!("unknown session `{session_id}`")),
                )
                .await?;
            return Ok(());
        }

        let content = match parsed.prompt.into_content_blocks(self.attachment_max_bytes) {
            Ok(content) => content,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(id, RpcError::invalid_params(err))
                    .await?;
                return Ok(());
            }
        };

        let cmd = SessionCommand::Prompt(QueuedPrompt {
            id: id.clone(),
            user_message: Message {
                role: Role::User,
                content,
            },
        });
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    pub(super) async fn handle_session_steering(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionSteeringParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };

        let mode = match parsed.mode.as_deref() {
            None | Some("queue") => SteeringMode::Queue,
            Some("interrupt") => SteeringMode::Interrupt,
            Some(other) => {
                _ = self
                    .writer
                    .send_error(
                        id,
                        RpcError::invalid_params(format!(
                            "invalid steering mode `{other}`: expected `queue` or `interrupt`"
                        )),
                    )
                    .await?;
                return Ok(());
            }
        };

        let message = match parsed
            .prompt
            .into_steering_message(self.attachment_max_bytes)
        {
            Ok(message) => message,
            Err(err) => {
                _ = self
                    .writer
                    .send_error(id, RpcError::invalid_params(err))
                    .await?;
                return Ok(());
            }
        };

        let cmd = SessionCommand::Steer {
            id: id.clone(),
            message,
            mode,
        };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_request)
            .await
    }

    pub(super) async fn handle_session_cancel(
        &mut self,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        let Some(parsed) = self
            .parse_params::<SessionCancelParams>(id.as_ref(), params)
            .await?
        else {
            return Ok(());
        };
        let cmd = SessionCommand::CancelSession { id: id.clone() };
        self.dispatch_session_command(&parsed.session_id, id, cmd, RpcError::invalid_params)
            .await
    }

    pub(super) async fn handle_cancel_request(
        &mut self,
        method: &str,
        id: Option<Value>,
        params: Option<Value>,
    ) -> Result<()> {
        if let Some(id) = id {
            _ = self.writer.send_result(id, json!({})).await?;
        }
        let target_field = if method == CANCEL_REQUEST_UNDERSCORE_METHOD {
            "requestId"
        } else {
            "id"
        };
        let Some(target_id) = params.as_ref().and_then(|v| v.get(target_field)).cloned() else {
            return Ok(());
        };
        for handle in self.sessions.values() {
            _ = handle.cmd_tx.send(SessionCommand::CancelRequest {
                target_id: target_id.clone(),
            });
        }
        Ok(())
    }

    async fn dispatch_session_command(
        &mut self,
        session_id: &str,
        id: Option<Value>,
        cmd: SessionCommand,
        unknown_err: fn(String) -> RpcError,
    ) -> Result<()> {
        if let Some(handle) = self.sessions.get(session_id)
            && handle.cmd_tx.send(cmd).is_ok()
        {
            return Ok(());
        }
        _ = self
            .writer
            .send_error(id, unknown_err(format!("unknown session `{session_id}`")))
            .await?;
        Ok(())
    }
}
