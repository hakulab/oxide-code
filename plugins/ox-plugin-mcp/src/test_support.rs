//! Shared `wiremock` helpers for `ox-plugin-mcp` unit tests.

use serde_json::{Value, json};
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
