//! Streamable HTTP JSON-RPC 2.0 MCP client transport.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;

use super::McpError;
use super::wire::extract_rpc_result;
use crate::config::HttpServerConfig;

/// Streamable HTTP JSON-RPC 2.0 MCP client.
pub struct HttpMcpClient {
    client: reqwest::Client,
    url: String,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpMcpClient {
    pub(super) fn new(config: &HttpServerConfig) -> Result<Self, McpError> {
        let mut default_headers = reqwest::header::HeaderMap::new();
        for (name, value) in &config.headers {
            let header_name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                    McpError::InvalidHeader {
                        name: name.clone(),
                        reason: err.to_string(),
                    }
                })?;
            let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|err| {
                McpError::InvalidHeader {
                    name: name.clone(),
                    reason: err.to_string(),
                }
            })?;
            default_headers.insert(header_name, header_value);
        }

        let client = reqwest::Client::builder()
            .default_headers(default_headers)
            .timeout(config.timeout())
            .build()?;

        Ok(Self {
            client,
            url: config.url.clone(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    async fn post_json(&self, payload: &impl Serialize) -> Result<reqwest::Response, McpError> {
        let mut req = self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(payload);

        if let Some(session_id) = self.session_id.lock().await.as_ref() {
            req = req.header("mcp-session-id", session_id);
        }

        Ok(req.send().await?)
    }

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = ox_jsonrpc::Request::new(id, method, params);

        let resp = self.post_json(&payload).await?;
        let status = resp.status();
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().await = Some(sid.to_owned());
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = resp.text().await?;

        if !status.is_success() {
            return Err(McpError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        let msg = if content_type.contains("text/event-stream") {
            parse_sse_json_rpc(&body, id)?
        } else {
            serde_json::from_str(&body)?
        };
        extract_rpc_result(&msg)
    }

    pub(super) async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = ox_jsonrpc::Notification::new(method, params);

        let resp = self.post_json(&payload).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(McpError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        Ok(())
    }
}

fn parse_sse_json_rpc(body: &str, expected_id: u64) -> Result<Value, McpError> {
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let trimmed = data.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed)?;
        if value.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return Ok(value);
        }
    }
    Err(McpError::MalformedResponse)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use indoc::indoc;
    use serde_json::json;

    use super::*;

    #[test]
    fn http_client_rejects_invalid_headers() {
        let cases = [("bad header", "ok"), ("x-valid", "line1\nline2")];
        for (name, value) in cases {
            let mut headers = BTreeMap::new();
            headers.insert(name.to_owned(), value.to_owned());
            let config = HttpServerConfig {
                url: "http://127.0.0.1:1/mcp".to_owned(),
                headers,
                timeout_ms: Some(1_000),
                defer_tools: None,
            };
            let err = HttpMcpClient::new(&config)
                .err()
                .expect("invalid header should fail");
            assert!(
                matches!(err, McpError::InvalidHeader { name: ref n, .. } if n == name),
                "unexpected error for header `{name}`: {err:?}"
            );
        }
    }

    #[test]
    fn parse_sse_json_rpc_extracts_matching_id() {
        let sse = indoc! {r#"
            event: message
            data: {"jsonrpc":"2.0","method":"notifications/progress","params":{}}

            event: message
            data: {"jsonrpc":"2.0","id":2,"result":{"ok":true}}
        "#};
        let value = parse_sse_json_rpc(sse, 2).expect("parse sse");
        assert_eq!(value["result"]["ok"], json!(true));
    }

    #[test]
    fn parse_sse_json_rpc_returns_malformed_response_when_id_unmatched() {
        let body = indoc! {r#"
            event: message
            data: {"jsonrpc":"2.0","method":"notifications/progress","params":{}}

            event: message
            data: {"jsonrpc":"2.0","id":99,"result":{"ok":true}}
        "#};
        let err = parse_sse_json_rpc(body, 42).expect_err("unmatched response id should fail");
        assert!(matches!(err, McpError::MalformedResponse));
    }
}
