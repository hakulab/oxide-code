//! Shared `wiremock` and async HTTP helpers for `ox-plugin-mcp` unit tests.

use std::future::Future;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Builder for mounting a mock Streamable HTTP MCP JSON-RPC server on a [`MockServer`].
#[derive(Default)]
pub(crate) struct MockMcpServerBuilder {
    path: Option<String>,
    required_headers: Vec<(String, String)>,
    session_id: Option<String>,
    tools: Vec<(String, String, Option<Value>)>,
    call_text_reply: Option<String>,
}

impl MockMcpServerBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn path(mut self, endpoint: impl Into<String>) -> Self {
        self.path = Some(endpoint.into());
        self
    }

    pub(crate) fn require_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.required_headers.push((name.into(), value.into()));
        self
    }

    pub(crate) fn session_id(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }

    pub(crate) fn tool(mut self, name: impl Into<String>, description: impl Into<String>) -> Self {
        self.tools.push((name.into(), description.into(), None));
        self
    }

    pub(crate) fn tool_with_annotations(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        annotations: Value,
    ) -> Self {
        self.tools
            .push((name.into(), description.into(), Some(annotations)));
        self
    }

    pub(crate) fn call_text_reply(mut self, text: impl Into<String>) -> Self {
        self.call_text_reply = Some(text.into());
        self
    }

    pub(crate) async fn mount(self, server: &MockServer) {
        let mut mock = Mock::given(method("POST"));
        if let Some(endpoint) = self.path {
            mock = mock.and(path(endpoint));
        }
        for (name, value) in self.required_headers {
            mock = mock.and(header(name.as_str(), value.as_str()));
        }

        let session_id = self.session_id;
        let tools: Vec<Value> = self
            .tools
            .into_iter()
            .map(|(name, description, annotations)| {
                let mut entry = json!({
                    "name": name,
                    "description": description,
                    "inputSchema": { "type": "object" }
                });
                if let Some(annotations) = annotations {
                    entry["annotations"] = annotations;
                }
                entry
            })
            .collect();
        let call_text_reply = self.call_text_reply;

        mock.respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    let mut resp = ResponseTemplate::new(200);
                    if let Some(ref sid) = session_id {
                        resp = resp.insert_header("mcp-session-id", sid.as_str());
                    }
                    resp.set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock", "version": "1.0.0" }
                        }
                    }))
                }

                "notifications/initialized" => ResponseTemplate::new(202),

                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": tools }
                })),

                "tools/call" => match call_text_reply {
                    Some(ref text) => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }
                    })),

                    None => ResponseTemplate::new(400),
                },

                _ => ResponseTemplate::new(400),
            }
        })
        .mount(server)
        .await;
    }
}

/// HTTP response produced by an [`AsyncMcpTestServer`] handler, with an optional post-flush
/// signal that fires only after the response bytes are written and the socket closes.
pub(crate) struct AsyncMcpResponse {
    status: u16,
    body: Option<Value>,
    after_flush: Option<Arc<Notify>>,
}

impl AsyncMcpResponse {
    pub(crate) const fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
            after_flush: None,
        }
    }

    pub(crate) const fn empty(status: u16) -> Self {
        Self {
            status,
            body: None,
            after_flush: None,
        }
    }

    pub(crate) fn notify_after_flush(mut self, notify: Arc<Notify>) -> Self {
        self.after_flush = Some(notify);
        self
    }
}

/// Builds a standard MCP `initialize` success response for [`AsyncMcpTestServer`].
pub(crate) fn mcp_init_reply(
    id: &Value,
    server_name: &str,
    capabilities: &Value,
) -> AsyncMcpResponse {
    AsyncMcpResponse::json(
        200,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": capabilities,
                "serverInfo": { "name": server_name, "version": "1.0.0" }
            }
        }),
    )
}

/// Builds a standard MCP `tools/call` text reply for [`AsyncMcpTestServer`].
pub(crate) fn mcp_text_reply(id: &Value, text: &str) -> AsyncMcpResponse {
    AsyncMcpResponse::json(
        200,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }
        }),
    )
}

/// Minimal async HTTP/1.1 MCP JSON-RPC test server supporting `tokio::sync::Barrier` and
/// `tokio::sync::Notify` coordination across concurrent requests.
pub(crate) struct AsyncMcpTestServer {
    url: String,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl AsyncMcpTestServer {
    pub(crate) async fn start<F, Fut>(handler: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AsyncMcpResponse> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind async mock MCP listener");
        let addr = listener.local_addr().expect("listener addr");
        let shutdown = CancellationToken::new();
        let loop_shutdown = shutdown.clone();
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    biased;
                    () = loop_shutdown.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => stream,
                        Err(_) => break,
                    },
                };
                let req_handler = Arc::clone(&handler);
                let conn_shutdown = loop_shutdown.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        () = conn_shutdown.cancelled() => {}
                        () = serve_http_connection(stream, req_handler) => {}
                    }
                });
            }
        });

        Self {
            url: format!("http://{addr}/mcp"),
            shutdown,
            task,
        }
    }

    pub(crate) fn url(&self) -> String {
        self.url.clone()
    }
}

impl Drop for AsyncMcpTestServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}

async fn serve_http_connection<F, Fut>(stream: TcpStream, handler: Arc<F>)
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = AsyncMcpResponse> + Send + 'static,
{
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
        return;
    }
    let http_method = request_line.split_whitespace().next().unwrap_or("");

    let mut content_length = 0usize;
    loop {
        let mut header_line = String::new();
        if reader.read_line(&mut header_line).await.unwrap_or(0) == 0 {
            return;
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).await.is_err() {
        return;
    }

    let mut stream = reader.into_inner();
    if http_method != "POST" {
        _ = stream
            .write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        _ = stream.flush().await;
        return;
    }

    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        _ = stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        _ = stream.flush().await;
        return;
    };

    let response = handler(payload).await;
    let status = response.status;
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let encoded = response
        .body
        .map(|value| serde_json::to_vec(&value).expect("serialize mock MCP response"));
    let headers = match &encoded {
        Some(bytes) => {
            let content_len = bytes.len();
            format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
            )
        }
        None => {
            format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        }
    };
    _ = stream.write_all(headers.as_bytes()).await;
    if let Some(bytes) = encoded {
        _ = stream.write_all(&bytes).await;
    }
    _ = stream.flush().await;
    drop(stream);
    if let Some(notify) = response.after_flush {
        notify.notify_one();
    }
}
