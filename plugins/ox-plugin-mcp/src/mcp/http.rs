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
        extract_rpc_result(msg)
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
    use wiremock::matchers::{body_partial_json, header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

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

    #[tokio::test]
    async fn http_client_handles_sse_session_id_and_http_status() {
        let server = MockServer::start().await;

        let sse_body = indoc! {r#"
            event: message
            data: {"jsonrpc":"2.0","method":"notifications/progress","params":{}}

            event: message
            data: {"jsonrpc":"2.0","id":1,"result":{"pong":true}}
        "#};
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "ping"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "sid-sse-1")
                    .set_body_raw(sse_body, "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "next"})))
            .and(header("mcp-session-id", "sid-sse-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"step": 2}
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "fail"})))
            .and(header("mcp-session-id", "sid-sse-1"))
            .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
            .expect(1)
            .mount(&server)
            .await;

        let client = HttpMcpClient::new(&HttpServerConfig {
            url: server.uri(),
            headers: BTreeMap::new(),
            timeout_ms: Some(5_000),
            defer_tools: None,
        })
        .expect("create http client");

        let first = client.request("ping", json!({})).await.expect("sse reply");
        assert_eq!(first["pong"], json!(true));

        let second = client
            .request("next", json!({}))
            .await
            .expect("session id forwarded");
        assert_eq!(second["step"], json!(2));

        let err = client
            .request("fail", json!({}))
            .await
            .expect_err("non-2xx should error");
        assert!(matches!(
            err,
            McpError::HttpStatus {
                status: 503,
                ref body
            } if body == "service unavailable"
        ));
    }

    #[test]
    fn parse_sse_json_rpc_matches_id_or_errors_when_unmatched() {
        let sse = indoc! {r#"
            event: message
            data: {"jsonrpc":"2.0","method":"notifications/progress","params":{}}

            event: message
            data: {"jsonrpc":"2.0","id":2,"result":{"ok":true}}
        "#};
        let value = parse_sse_json_rpc(sse, 2).expect("parse sse");
        assert_eq!(value["result"]["ok"], json!(true));

        let err = parse_sse_json_rpc(sse, 42).expect_err("unmatched response id should fail");
        assert!(matches!(err, McpError::MalformedResponse));
    }
}
