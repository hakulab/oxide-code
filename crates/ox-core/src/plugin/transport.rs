//! Low-level NDJSON JSON-RPC 2.0 transport for plugin subprocesses and async streams.

use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use ox_jsonrpc::RpcError;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, BufReader};
use tokio::process::Command;

use super::{HostCallback, OX_STATE_DB_ENV, PluginConfig, PluginError};
use crate::process::{ProcessGroupChild, TERM_GRACE_PERIOD};

pub(super) struct RpcCall<'a> {
    pub(super) id: u64,
    pub(super) method: &'a str,
    pub(super) params: Value,
    pub(super) timeout: Duration,
}

pub(super) struct PluginTransport {
    child: Option<ProcessGroupChild>,
    stdin: Option<Pin<Box<dyn AsyncWrite + Send>>>,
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

        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child =
            ProcessGroupChild::spawn(&mut command).map_err(|source| PluginError::Spawn {
                program: program.clone(),
                source,
            })?;

        let stdin = child
            .take_stdin()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdin".into()))?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdout".into()))?;
        let stderr = child
            .take_stderr()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stderr".into()))?;

        let plugin_name = config.name.clone();
        _ = tokio::spawn(forward_stderr_lines(stderr, plugin_name));

        Ok(Self {
            child: Some(child),
            stdin: Some(Box::pin(stdin)),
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
            child: None,
            stdin: Some(Box::pin(writer)),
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
            let stdin = self.stdin.as_mut().ok_or(PluginError::Closed)?;
            ox_jsonrpc::write_message(stdin, &request).await?;
            self.await_response(callback, &expected_id).await
        })
        .await;

        if let Ok(result) = timed {
            result
        } else {
            self.poisoned = true;
            self.stdin = None;
            if let Some(mut child) = self.child.take() {
                child.terminate().await;
            }
            Err(PluginError::Timeout(timeout_ms))
        }
    }

    pub(super) async fn shutdown_child(&mut self) {
        self.poisoned = true;
        self.stdin = None;
        if let Some(mut child) = self.child.take()
            && tokio::time::timeout(TERM_GRACE_PERIOD, child.wait())
                .await
                .is_err()
        {
            child.terminate().await;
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

            let mut msg: Value = serde_json::from_str(&line)?;

            // Plugin-initiated request or notification.
            if let Some(Value::String(req_method)) =
                msg.as_object_mut().and_then(|obj| match obj.get("method") {
                    Some(Value::String(_)) => obj.remove("method"),
                    _ => None,
                })
            {
                self.dispatch_host_message(callback, &req_method, msg)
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

            if let Some(err_val) = msg.get_mut("error").map(Value::take) {
                let rpc_err: RpcError = serde_json::from_value(err_val)?;
                return Err(PluginError::Rpc {
                    code: rpc_err.code,
                    message: rpc_err.message,
                });
            }

            return msg
                .get_mut("result")
                .map(Value::take)
                .ok_or_else(|| PluginError::Protocol("JSON-RPC response missing `result`".into()));
        }
    }

    async fn dispatch_host_message(
        &mut self,
        callback: &dyn HostCallback,
        method: &str,
        mut msg: Value,
    ) -> Result<(), PluginError> {
        let params = msg.get_mut("params").map_or(Value::Null, Value::take);
        let Some(req_id) = msg.get_mut("id").map(Value::take) else {
            callback.handle_notification(method, params).await;
            return Ok(());
        };

        let reply = match callback.handle_request(method, params).await {
            Ok(result) => ox_jsonrpc::Response::ok(req_id, result),
            Err(error) => ox_jsonrpc::Response::err(req_id, error),
        };
        let stdin = self.stdin.as_mut().ok_or(PluginError::Closed)?;
        ox_jsonrpc::write_message(stdin, &reply).await?;
        Ok(())
    }
}

async fn forward_stderr_lines<R>(stderr: R, name: String)
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,

            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf);
                tracing::warn!(plugin = %name, stderr = %line, "plugin stderr");
            }

            Err(err) => {
                tracing::debug!(plugin = %name, error = %err, "failed reading plugin stderr");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::Value;
    use tokio::io::AsyncWriteExt as _;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Id, Level, Metadata, Subscriber};

    use super::{PluginConfig, PluginTransport, forward_stderr_lines};

    #[tokio::test]
    async fn forward_stderr_lines_emits_warn_events_and_survives_invalid_utf8() {
        let replacement = char::REPLACEMENT_CHARACTER;
        let cases: [(&str, &[u8], [&str; 2]); 2] = [
            (
                "demo-plugin",
                b"first warning\nsecond warning\n",
                ["first warning", "second warning"],
            ),
            (
                "binary-plugin",
                b"bad \xff\xfe bytes\r\nvalid after bad\n",
                [
                    &format!("bad {replacement}{replacement} bytes"),
                    "valid after bad",
                ],
            ),
        ];

        for (plugin, input, expected_lines) in cases {
            let events = Arc::new(Mutex::new(Vec::new()));
            let subscriber = CaptureSubscriber {
                events: Arc::clone(&events),
            };
            let _guard = tracing::subscriber::set_default(subscriber);

            let (mut writer, reader) = tokio::io::duplex(256);
            writer.write_all(input).await.expect("write mock stderr");
            drop(writer);

            forward_stderr_lines(reader, plugin.to_owned()).await;

            let expected: Vec<RecordedEvent> = expected_lines
                .into_iter()
                .map(|line| RecordedEvent {
                    level: Some(Level::WARN),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some(plugin.to_owned()),
                    stderr: Some(line.to_owned()),
                })
                .collect();
            assert_eq!(
                *events.lock().expect("lock events"),
                expected,
                "plugin `{plugin}`"
            );
        }
    }

    #[tokio::test]
    async fn spawn_pipes_child_stderr_into_tracing_warn() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: Arc::clone(&events),
        };
        let _guard = tracing::subscriber::set_default(subscriber);

        let config = PluginConfig {
            name: "stderr-child".to_owned(),
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "printf 'boom line 1\\nboom line 2\\n' >&2".to_owned(),
            ],
            enabled: None,
            timeout_ms: Some(2_000),
            env: BTreeMap::new(),
            config: Value::Null,
        };

        let _transport = PluginTransport::spawn(&config, None).expect("spawn plugin transport");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if events.lock().expect("lock events").len() >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for piped plugin stderr events"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let captured = events.lock().expect("lock events").clone();
        assert_eq!(
            captured,
            vec![
                RecordedEvent {
                    level: Some(Level::WARN),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("stderr-child".to_owned()),
                    stderr: Some("boom line 1".to_owned()),
                },
                RecordedEvent {
                    level: Some(Level::WARN),
                    message: Some("plugin stderr".to_owned()),
                    plugin: Some("stderr-child".to_owned()),
                    stderr: Some("boom line 2".to_owned()),
                },
            ]
        );
    }

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    struct RecordedEvent {
        level: Option<Level>,
        message: Option<String>,
        plugin: Option<String>,
        stderr: Option<String>,
    }

    #[derive(Default)]
    struct EventVisitor {
        event: RecordedEvent,
    }

    impl Visit for EventVisitor {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.record_field(field.name(), value.to_owned());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.record_field(field.name(), format!("{value:?}"));
        }
    }

    impl EventVisitor {
        fn record_field(&mut self, name: &str, value: String) {
            match name {
                "message" => self.event.message = Some(value),
                "plugin" => self.event.plugin = Some(value),
                "stderr" => self.event.stderr = Some(value),
                _ => {}
            }
        }
    }

    struct CaptureSubscriber {
        events: Arc<Mutex<Vec<RecordedEvent>>>,
    }

    impl Subscriber for CaptureSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = EventVisitor::default();
            visitor.event.level = Some(*event.metadata().level());
            event.record(&mut visitor);
            self.events
                .lock()
                .expect("lock captured events")
                .push(visitor.event);
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }
}
