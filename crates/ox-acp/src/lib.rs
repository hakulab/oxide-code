//! Agent Client Protocol (ACP) stdio frontend for `oxide-code`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio and bridges ACP sessions onto
//! [`ox_core::agent::Agent`].

mod prompt;
mod server;

use std::path::PathBuf;

use anyhow::Result;
use tokio::io::{AsyncRead, AsyncWrite};

use ox_core::agent::Agent;

/// Runs the ACP JSON-RPC 2.0 server on process stdin and stdout.
///
/// The `factory` closure builds an [`Agent`] for each prompt turn, receiving the session's optional
/// working directory override.
pub async fn run_stdio<F>(factory: F) -> Result<()>
where
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    serve_stdio(tokio::io::stdin(), tokio::io::stdout(), factory).await
}

/// Runs the ACP JSON-RPC 2.0 server over arbitrary async streams.
///
/// Reads newline-delimited JSON-RPC 2.0 requests from `reader` and writes responses and
/// `session/update` notifications to `writer` until `shutdown` is received or `reader` reaches EOF.
pub async fn serve_stdio<R, W, F>(reader: R, writer: W, factory: F) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    server::serve_stdio(reader, writer, factory).await
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use anyhow::{Result, anyhow};
    use async_trait::async_trait;
    use futures_util::stream;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{AsyncWriteExt as _, BufReader, DuplexStream, duplex};
    use tokio::task::JoinHandle;

    use ox_core::agent::{Agent, AgentConfig};
    use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
    use ox_core::test_support::ScriptedWire;
    use ox_core::tools::{ToolContext, ToolRegistry};
    use ox_jsonrpc::{
        INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
    };

    use super::*;

    type TurnOutcome = std::result::Result<Vec<ResponseEvent>, ClientError>;

    fn scripted_wire(turns: Vec<TurnOutcome>) -> Arc<ScriptedWire> {
        Arc::new(ScriptedWire::new(
            turns
                .into_iter()
                .map(|turn| turn.map(|events| events.into_iter().map(Ok).collect()))
                .collect(),
        ))
    }

    struct BlockingWire;

    #[async_trait]
    impl Wire for BlockingWire {
        async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
            let pending = stream::pending();
            Ok(Box::pin(pending))
        }
    }

    fn make_agent(wire: Arc<dyn Wire>, cwd: PathBuf) -> Agent {
        Agent::new(
            wire,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(cwd),
            AgentConfig::new("gemini-4-neon"),
        )
    }

    struct TestHarness {
        client_tx: Option<DuplexStream>,
        client_rx: BufReader<DuplexStream>,
        server_task: JoinHandle<Result<()>>,
    }

    impl TestHarness {
        fn spawn_with_factory<F>(factory: F) -> Self
        where
            F: FnMut(Option<PathBuf>) -> Result<Agent> + Send + 'static,
        {
            let (client_tx, server_rx) = duplex(16 * 1024);
            let (server_tx, client_rx) = duplex(16 * 1024);
            let server_task =
                tokio::spawn(async move { serve_stdio(server_rx, server_tx, factory).await });
            Self {
                client_tx: Some(client_tx),
                client_rx: BufReader::new(client_rx),
                server_task,
            }
        }

        fn spawn_with_wire(wire: Arc<dyn Wire>, default_cwd: PathBuf) -> Self {
            Self::spawn_with_factory(move |cwd| {
                Ok(make_agent(
                    Arc::clone(&wire),
                    cwd.unwrap_or_else(|| default_cwd.clone()),
                ))
            })
        }

        async fn send(&mut self, value: &Value) -> Result<()> {
            let tx = self
                .client_tx
                .as_mut()
                .ok_or_else(|| anyhow!("client_tx already closed"))?;
            ox_jsonrpc::write_message(tx, value).await?;
            Ok(())
        }

        async fn send_raw(&mut self, bytes: &[u8]) -> Result<()> {
            let tx = self
                .client_tx
                .as_mut()
                .ok_or_else(|| anyhow!("client_tx already closed"))?;
            tx.write_all(bytes).await?;
            tx.flush().await?;
            Ok(())
        }

        async fn read(&mut self) -> Result<Value> {
            let line = ox_jsonrpc::read_line(&mut self.client_rx)
                .await?
                .ok_or_else(|| anyhow!("unexpected EOF from server"))?;
            Ok(serde_json::from_str(&line)?)
        }

        fn close(&mut self) {
            self.client_tx.take();
        }

        async fn finish(mut self) -> Result<()> {
            self.close();
            self.server_task.await?
        }
    }

    #[tokio::test]
    async fn initialize_session_prompt_and_shutdown_over_duplex() -> Result<()> {
        let dir = TempDir::new()?;
        let wire = scripted_wire(vec![Ok(vec![
            ResponseEvent::ReasoningDelta {
                text: "plan".to_owned(),
                signature: None,
            },
            ResponseEvent::TextDelta("hello ".to_owned()),
            ResponseEvent::TextDelta("world".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ])]);
        let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .await?;
        let init = harness.read().await?;
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "ox");

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }))
            .await?;
        let created = harness.read().await?;
        assert_eq!(created["result"]["sessionId"], "session-1");

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": {
                    "sessionId": "session-1",
                    "prompt": [{ "type": "text", "text": "say hi" }],
                },
            }))
            .await?;

        let thought = harness.read().await?;
        assert_eq!(thought["method"], "session/update");
        assert_eq!(
            thought["params"]["update"]["sessionUpdate"],
            "agent_thought_chunk"
        );
        assert_eq!(thought["params"]["update"]["content"]["text"], "plan");

        let chunk1 = harness.read().await?;
        assert_eq!(
            chunk1["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(chunk1["params"]["update"]["content"]["text"], "hello ");

        let chunk2 = harness.read().await?;
        assert_eq!(chunk2["params"]["update"]["content"]["text"], "world");

        let prompt_resp = harness.read().await?;
        assert_eq!(prompt_resp["id"], 3);
        assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown" }))
            .await?;
        let shutdown = harness.read().await?;
        assert_eq!(shutdown["id"], 4);
        assert_eq!(shutdown["result"], json!({}));

        harness.finish().await
    }

    #[tokio::test]
    async fn streams_tool_call_and_tool_result_updates() -> Result<()> {
        let dir = TempDir::new()?;
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello from disk\n")?;

        let wire = scripted_wire(vec![
            Ok(vec![
                ResponseEvent::ToolCall {
                    id: "call_1".to_owned(),
                    name: "read".to_owned(),
                    arguments: json!({ "path": "note.txt" }),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ]),
            Ok(vec![
                ResponseEvent::TextDelta("read it".to_owned()),
                ResponseEvent::Done(StopReason::MaxTokens),
            ]),
        ]);
        let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new" }))
            .await?;
        _ = harness.read().await?;

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "read note.txt" },
            }))
            .await?;

        let start = harness.read().await?;
        assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(start["params"]["update"]["toolCallId"], "call_1");
        assert_eq!(start["params"]["update"]["status"], "in_progress");

        let result = harness.read().await?;
        assert_eq!(
            result["params"]["update"]["sessionUpdate"],
            "tool_call_update"
        );
        assert_eq!(result["params"]["update"]["status"], "completed");

        let text = harness.read().await?;
        assert_eq!(text["params"]["update"]["content"]["text"], "read it");

        let done = harness.read().await?;
        assert_eq!(done["result"]["stopReason"], "max_tokens");

        harness.finish().await
    }

    #[tokio::test]
    async fn session_cancel_aborts_in_flight_prompt() -> Result<()> {
        let dir = TempDir::new()?;
        let mut harness =
            TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new" }))
            .await?;
        _ = harness.read().await?;

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "hang" },
            }))
            .await?;
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": "session-1" },
            }))
            .await?;

        let cancel_resp = harness.read().await?;
        assert_eq!(cancel_resp["id"], 3);
        assert_eq!(cancel_resp["result"], json!({}));

        let prompt_resp = harness.read().await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        harness.finish().await
    }

    #[tokio::test]
    async fn handles_jsonrpc_and_agent_errors() -> Result<()> {
        let mut harness = TestHarness::spawn_with_factory(|_cwd| Err(anyhow!("boom")));

        // Parse error
        harness.send_raw(b"not json\n\n").await?;
        let parse_err = harness.read().await?;
        assert_eq!(parse_err["error"]["code"], PARSE_ERROR);

        // Invalid jsonrpc version
        harness
            .send(&json!({ "jsonrpc": "1.0", "id": 1, "method": "initialize" }))
            .await?;
        let ver_err = harness.read().await?;
        assert_eq!(ver_err["error"]["code"], INVALID_REQUEST);

        // Unknown method
        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "unknown/method" }))
            .await?;
        let method_err = harness.read().await?;
        assert_eq!(method_err["error"]["code"], METHOD_NOT_FOUND);

        // Unknown session on cancel
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": "missing" },
            }))
            .await?;
        let cancel_err = harness.read().await?;
        assert_eq!(cancel_err["error"]["code"], INVALID_PARAMS);

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 4, "method": "session/new" }))
            .await?;
        _ = harness.read().await?;

        // Idle cancel succeeds.
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "session/cancel",
                "params": { "sessionId": "session-1" },
            }))
            .await?;
        let idle_cancel = harness.read().await?;
        assert_eq!(idle_cancel["result"], json!({}));

        // Factory error becomes internal error.
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "hi" },
            }))
            .await?;
        let internal_err = harness.read().await?;
        assert_eq!(internal_err["error"]["code"], INTERNAL_ERROR);

        harness.finish().await
    }

    #[tokio::test]
    async fn rejects_invalid_params_and_unknown_sessions() -> Result<()> {
        let mut harness = TestHarness::spawn_with_factory(|_cwd| Err(anyhow!("unused")));

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": "bad" }))
            .await?;
        assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt" }))
            .await?;
        assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": { "wrong": true },
            }))
            .await?;
        assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/prompt",
                "params": { "sessionId": "missing", "prompt": "hi" },
            }))
            .await?;
        assert_eq!(harness.read().await?["error"]["code"], INVALID_PARAMS);

        harness.finish().await
    }

    #[tokio::test]
    async fn suppresses_errors_for_notifications_and_handles_mid_prompt_shutdown() -> Result<()> {
        let dir = TempDir::new()?;
        let mut harness =
            TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

        // Notification with invalid params (no `id`) must not emit an error response.
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "method": "session/prompt",
                "params": { "wrong": true },
            }))
            .await?;

        // Next valid request should be the very first response on the stream.
        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }))
            .await?;
        let new_resp = harness.read().await?;
        assert_eq!(new_resp["id"], 1);
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        // Start a hanging prompt, then send `shutdown` mid-prompt.
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": "hang" },
            }))
            .await?;
        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown" }))
            .await?;

        let prompt_resp = harness.read().await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        let shutdown_resp = harness.read().await?;
        assert_eq!(shutdown_resp["id"], 3);
        assert_eq!(shutdown_resp["result"], json!({}));

        harness.finish().await
    }

    #[tokio::test]
    async fn in_flight_prompt_rejects_invalid_version_and_unsupported_concurrent_requests()
    -> Result<()> {
        let dir = TempDir::new()?;
        let mut harness =
            TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }))
            .await?;
        let new_resp = harness.read().await?;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": "hang" },
            }))
            .await?;

        // Invalid jsonrpc version while a prompt is in flight.
        harness
            .send(&json!({
                "jsonrpc": "1.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": session_id },
            }))
            .await?;
        let version_err = harness.read().await?;
        assert_eq!(version_err["id"], 3);
        assert_eq!(version_err["error"]["code"], INVALID_REQUEST);

        // Unsupported concurrent request while a prompt is in flight.
        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 4, "method": "session/new", "params": {} }))
            .await?;
        let concurrent_err = harness.read().await?;
        assert_eq!(concurrent_err["id"], 4);
        assert_eq!(concurrent_err["error"]["code"], INVALID_REQUEST);

        // Cancel the in-flight prompt and shut down cleanly.
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "session/cancel",
                "params": { "sessionId": session_id },
            }))
            .await?;
        let cancel_resp = harness.read().await?;
        assert_eq!(cancel_resp["id"], 5);
        assert_eq!(cancel_resp["result"], json!({}));

        let prompt_resp = harness.read().await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 6, "method": "shutdown" }))
            .await?;
        let shutdown_resp = harness.read().await?;
        assert_eq!(shutdown_resp["id"], 6);

        harness.finish().await
    }

    #[tokio::test]
    async fn prompt_agent_error_emits_internal_error() -> Result<()> {
        let dir = TempDir::new()?;
        let wire = scripted_wire(vec![Err(ClientError::StreamParse(
            "upstream boom".to_owned(),
        ))]);
        let mut harness = TestHarness::spawn_with_wire(wire, dir.path().to_path_buf());

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }))
            .await?;
        _ = harness.read().await?;

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "fail" },
            }))
            .await?;
        let err_resp = harness.read().await?;
        assert_eq!(err_resp["id"], 2);
        assert_eq!(err_resp["error"]["code"], INTERNAL_ERROR);

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "wrong": true },
            }))
            .await?;
        let cancel_err = harness.read().await?;
        assert_eq!(cancel_err["id"], 3);
        assert_eq!(cancel_err["error"]["code"], INVALID_PARAMS);

        harness.finish().await
    }

    #[tokio::test]
    async fn stdin_eof_mid_prompt_cancels_and_ignores_in_flight_blank_lines() -> Result<()> {
        let dir = TempDir::new()?;
        let mut harness =
            TestHarness::spawn_with_wire(Arc::new(BlockingWire), dir.path().to_path_buf());

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {} }))
            .await?;
        _ = harness.read().await?;

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "hang" },
            }))
            .await?;

        harness.send_raw(b"\n").await?;
        harness.close();

        let prompt_resp = harness.read().await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        harness.finish().await
    }

    struct DropNotifier(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropNotifier {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                _ = tx.send(());
            }
        }
    }

    struct BlockingTool {
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        dropped: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl ox_core::tools::Tool for BlockingTool {
        fn spec(&self) -> ox_core::message::ToolSpec {
            ox_core::message::ToolSpec {
                name: "block_forever".into(),
                description: "Blocks until cancelled.".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
            }
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
        ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
            if let Some(tx) = self.started.lock().unwrap().take() {
                _ = tx.send(());
            }
            let _guard = DropNotifier(self.dropped.lock().unwrap().take());
            std::future::pending::<()>().await;
            Ok(ox_core::tools::ToolOutput::ok("unreachable"))
        }
    }

    #[tokio::test]
    async fn session_cancel_cancels_in_flight_tool_execution() -> Result<()> {
        let dir = TempDir::new()?;
        let default_cwd = dir.path().to_path_buf();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let tool: Arc<dyn ox_core::tools::Tool> = Arc::new(BlockingTool {
            started: std::sync::Mutex::new(Some(started_tx)),
            dropped: std::sync::Mutex::new(Some(dropped_tx)),
        });

        let mut harness = TestHarness::spawn_with_factory(move |cwd| {
            let wire = scripted_wire(vec![Ok(vec![
                ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "block_forever".into(),
                    arguments: json!({}),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ])]);
            let mut tools = ToolRegistry::new();
            tools.register(Arc::clone(&tool));
            let tool_ctx = ToolContext::new(cwd.unwrap_or_else(|| default_cwd.clone()));
            Ok(Agent::new(
                wire,
                Arc::new(tools),
                tool_ctx,
                AgentConfig::new("mock-model"),
            ))
        });

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new" }))
            .await?;
        _ = harness.read().await?;

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": "session-1", "prompt": "run tool" },
            }))
            .await?;

        let tool_update = harness.read().await?;
        assert_eq!(
            tool_update["params"]["update"]["sessionUpdate"],
            "tool_call"
        );
        started_rx.await?;

        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/cancel",
                "params": { "sessionId": "session-1" },
            }))
            .await?;

        let cancel_resp = harness.read().await?;
        assert_eq!(cancel_resp["id"], 3);

        let prompt_resp = harness.read().await?;
        assert_eq!(prompt_resp["id"], 2);
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");

        tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx).await??;

        harness.finish().await
    }

    #[tokio::test]
    async fn multimodal_prompt_blocks_convert_and_reject_invalid_inputs() -> Result<()> {
        let dir = TempDir::new()?;
        let png_path = dir.path().join("chart.png");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\nfake")?;

        let wire = scripted_wire(vec![Ok(vec![
            ResponseEvent::TextDelta("seen".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ])]);
        let mut harness = TestHarness::spawn_with_wire(
            Arc::clone(&wire) as Arc<dyn Wire>,
            dir.path().to_path_buf(),
        );

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .await?;
        let init = harness.read().await?;
        let caps = &init["result"]["capabilities"]["promptCapabilities"];
        assert_eq!(caps["embeddedContext"], true);
        assert_eq!(caps["image"], true);
        assert_eq!(caps["audio"], true);

        harness
            .send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }))
            .await?;
        _ = harness.read().await?;

        // Invalid embedded resource, non-file://, and remote-host resource_link return
        // INVALID_PARAMS.
        for (id, block) in [
            (
                3,
                json!({ "type": "resource", "resource": { "uri": "file:///a.txt" } }),
            ),
            (
                4,
                json!({ "type": "resource_link", "uri": "https://example.com/a.png" }),
            ),
            (
                5,
                json!({ "type": "resource_link", "uri": "file://remotehost/a.png" }),
            ),
        ] {
            harness
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/prompt",
                    "params": { "sessionId": "session-1", "prompt": [block] },
                }))
                .await?;
            let err_resp = harness.read().await?;
            assert_eq!(err_resp["error"]["code"], INVALID_PARAMS);
        }

        // Valid multimodal prompt with all five block kinds succeeds with clean history.
        let file_uri = format!("file://{}", png_path.display());
        harness
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "session/prompt",
                "params": {
                    "sessionId": "session-1",
                    "prompt": [
                        { "type": "text", "text": "inspect" },
                        { "type": "image", "data": "aW1n", "mimeType": "image/png" },
                        { "type": "audio", "data": "YXVk", "mimeType": "audio/wav" },
                        { "type": "resource", "resource": { "uri": "file:///note.md", "text": "ctx" } },
                        { "type": "resource", "resource": { "uri": "file:///doc.pdf", "mimeType": "application/pdf", "blob": "cGRm" } },
                        { "type": "resource_link", "uri": file_uri },
                    ],
                },
            }))
            .await?;
        _ = harness.read().await?;
        let ok_resp = harness.read().await?;
        assert_eq!(ok_resp["id"], 6);
        assert_eq!(ok_resp["result"]["stopReason"], "end_turn");

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].messages.len(), 1);
        assert_eq!(recorded[0].messages[0].content.len(), 6);

        harness.finish().await
    }
}
