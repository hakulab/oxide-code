//! Low-level NDJSON JSON-RPC 2.0 transport for plugin subprocesses and async streams.

use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};

use ox_jsonrpc::RpcError;

use super::{HostCallback, OX_STATE_DB_ENV, PluginConfig, PluginError};

pub(super) struct RpcCall<'a> {
    pub(super) id: u64,
    pub(super) method: &'a str,
    pub(super) params: Value,
    pub(super) timeout: Duration,
}

pub(super) struct PluginTransport {
    _child: Option<Child>,
    stdin: Pin<Box<dyn AsyncWrite + Send>>,
    stdout: BufReader<Pin<Box<dyn AsyncRead + Send>>>,
    poisoned: bool,
}

impl PluginTransport {
    pub(super) fn spawn(
        config: &PluginConfig,
        state_db_path: Option<&Path>,
    ) -> Result<Self, PluginError> {
        let (program, args) = config
            .command
            .split_first()
            .ok_or(PluginError::EmptyCommand)?;

        let mut command = Command::new(program);
        command.args(args).envs(&config.env);
        if let Some(path) = state_db_path
            && !config.env.contains_key(OX_STATE_DB_ENV)
        {
            command.env(OX_STATE_DB_ENV, path);
        }

        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| PluginError::Spawn {
                program: program.clone(),
                source,
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdout".into()))?;

        Ok(Self {
            _child: Some(child),
            stdin: Box::pin(stdin),
            stdout: BufReader::new(Box::pin(stdout)),
            poisoned: false,
        })
    }

    pub(super) fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        Self {
            _child: None,
            stdin: Box::pin(writer),
            stdout: BufReader::new(Box::pin(reader)),
            poisoned: false,
        }
    }

    pub(super) async fn send_request_locked(
        &mut self,
        callback: &dyn HostCallback,
        call: RpcCall<'_>,
    ) -> Result<Value, PluginError> {
        if self.poisoned {
            return Err(PluginError::Closed);
        }

        let request = ox_jsonrpc::Request::new(call.id, call.method, call.params);
        let expected_id = json!(call.id);
        let timeout_ms = u64::try_from(call.timeout.as_millis()).unwrap_or(u64::MAX);

        let timed = tokio::time::timeout(call.timeout, async {
            ox_jsonrpc::write_message(&mut self.stdin, &request).await?;
            self.await_response(callback, &expected_id).await
        })
        .await;

        if let Ok(result) = timed {
            result
        } else {
            self.poisoned = true;
            Err(PluginError::Timeout(timeout_ms))
        }
    }

    async fn await_response(
        &mut self,
        callback: &dyn HostCallback,
        expected_id: &Value,
    ) -> Result<Value, PluginError> {
        loop {
            let Some(line) = ox_jsonrpc::read_line(&mut self.stdout).await? else {
                return Err(PluginError::Closed);
            };

            let msg: Value = serde_json::from_str(&line)?;

            // Plugin-initiated request or notification.
            if let Some(req_method) = msg.get("method").and_then(Value::as_str) {
                self.dispatch_host_message(callback, req_method, &msg)
                    .await?;
                continue;
            }

            // Response to our pending request.
            let resp_id = msg.get("id").ok_or_else(|| {
                PluginError::Protocol("JSON-RPC message missing both `method` and `id`".into())
            })?;
            if resp_id != expected_id {
                return Err(PluginError::Protocol(format!(
                    "mismatched response id: expected {expected_id}, got {resp_id}"
                )));
            }

            if let Some(err_val) = msg.get("error") {
                let rpc_err: RpcError = serde_json::from_value(err_val.clone())?;
                return Err(PluginError::Rpc {
                    code: rpc_err.code,
                    message: rpc_err.message,
                });
            }

            return msg
                .get("result")
                .cloned()
                .ok_or_else(|| PluginError::Protocol("JSON-RPC response missing `result`".into()));
        }
    }

    async fn dispatch_host_message(
        &mut self,
        callback: &dyn HostCallback,
        method: &str,
        msg: &Value,
    ) -> Result<(), PluginError> {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(req_id) = msg.get("id").cloned() else {
            callback.handle_notification(method, params).await;
            return Ok(());
        };

        let reply = match callback.handle_request(method, params).await {
            Ok(result) => ox_jsonrpc::Response::ok(req_id, result),
            Err(error) => ox_jsonrpc::Response::err(req_id, error),
        };
        ox_jsonrpc::write_message(&mut self.stdin, &reply).await?;
        Ok(())
    }
}
