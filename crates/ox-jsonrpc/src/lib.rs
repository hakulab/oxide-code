//! Protocol-agnostic JSON-RPC 2.0 wire types and NDJSON async framing helpers.

mod server;

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub use server::{DispatchAction, parse_optional_params, serve_ndjson};

/// JSON-RPC protocol version string (`"2.0"`).
pub const JSONRPC_VERSION: &str = "2.0";

/// JSON-RPC 2.0 standard error code for invalid JSON.
pub const PARSE_ERROR: i64 = -32700;

/// JSON-RPC 2.0 standard error code for an invalid request object.
pub const INVALID_REQUEST: i64 = -32600;

/// JSON-RPC 2.0 standard error code for an unknown method.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC 2.0 standard error code for invalid method parameters.
pub const INVALID_PARAMS: i64 = -32602;

/// JSON-RPC 2.0 standard error code for an internal server error.
pub const INTERNAL_ERROR: i64 = -32603;

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    /// Numeric JSON-RPC error code.
    pub code: i64,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error details.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Constructs a JSON-RPC error with the given code and message.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Attaches structured error details to this error.
    #[must_use]
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// Constructs a standard `-32700` parse error.
    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::new(PARSE_ERROR, message)
    }

    /// Constructs a standard `-32600` invalid-request error.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(INVALID_REQUEST, message)
    }

    /// Constructs a standard `-32601` method-not-found error.
    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("method not found: {method}"))
    }

    /// Constructs a standard `-32602` invalid-params error.
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    /// Constructs a standard `-32603` internal error.
    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }
}

/// JSON-RPC 2.0 request or notification message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// JSON-RPC version string (`"2.0"`).
    pub jsonrpc: String,
    /// Request identifier (`None` for notifications).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// Target RPC method name.
    pub method: String,
    /// Optional method parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    /// Constructs a JSON-RPC 2.0 request with an `id`, `method`, and `params`.
    pub fn new(id: impl Into<Value>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id.into()),
            method: method.into(),
            params: Some(params),
        }
    }

    /// Constructs a JSON-RPC 2.0 notification (no `id`) with `method` and `params`.
    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: None,
            method: method.into(),
            params: Some(params),
        }
    }

    /// Returns `true` when [`Self::jsonrpc`] equals [`JSONRPC_VERSION`].
    pub fn is_valid_version(&self) -> bool {
        self.jsonrpc == JSONRPC_VERSION
    }
}

/// JSON-RPC 2.0 notification message (a request without an `id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    /// JSON-RPC version string (`"2.0"`).
    pub jsonrpc: String,
    /// Target RPC method name.
    pub method: String,
    /// Optional notification parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Notification {
    /// Constructs a JSON-RPC 2.0 notification with `method` and `params`.
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.into(),
            params: Some(params),
        }
    }
}

/// JSON-RPC 2.0 response message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    /// JSON-RPC version string (`"2.0"`).
    pub jsonrpc: String,
    /// Matching request identifier.
    pub id: Value,
    /// Successful result payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error payload when the request failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    /// Constructs a successful JSON-RPC 2.0 response.
    pub fn ok(id: impl Into<Value>, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.into(),
            result: Some(result),
            error: None,
        }
    }

    /// Constructs an error JSON-RPC 2.0 response.
    pub fn err(id: impl Into<Value>, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.into(),
            result: None,
            error: Some(error),
        }
    }

    /// Converts this response into a `Result`, returning `Err` when `error` is set or when
    /// `result` is missing.
    pub fn into_result(self) -> Result<Value, RpcError> {
        if let Some(err) = self.error {
            return Err(err);
        }
        self.result
            .ok_or_else(|| RpcError::internal_error("JSON-RPC response missing result payload"))
    }
}

/// Parses a single JSON-RPC 2.0 request line, returning an error [`Response`] on invalid JSON or a
/// non-`"2.0"` `jsonrpc` version.
#[expect(
    clippy::result_large_err,
    reason = "Response is serialized directly to the wire and is comparable in size to Request"
)]
pub fn parse_request(line: &str) -> Result<Request, Response> {
    let request = match serde_json::from_str::<Request>(line) {
        Ok(request) => request,
        Err(err) => {
            return Err(Response::err(
                Value::Null,
                RpcError::parse_error(format!("invalid JSON-RPC request: {err}")),
            ));
        }
    };

    if !request.is_valid_version() {
        let id = request.id.unwrap_or(Value::Null);
        return Err(Response::err(
            id,
            RpcError::invalid_request(format!(
                "unsupported jsonrpc version: expected {JSONRPC_VERSION:?}, got {:?}",
                request.jsonrpc
            )),
        ));
    }

    Ok(request)
}

/// Reads the next non-empty NDJSON line from `reader`, returning `Ok(None)` on EOF.
pub async fn read_line<R>(reader: &mut R) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_owned()));
        }
    }
}

/// Serializes `payload` as a single NDJSON line, writes it to `writer`, and flushes.
pub async fn write_message<W, T>(writer: &mut W, payload: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize + ?Sized,
{
    let mut bytes = serde_json::to_vec(payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::BufReader;

    use super::*;

    #[test]
    fn rpc_error_constructors_set_expected_codes() {
        let parse = RpcError::parse_error("bad json");
        assert_eq!(parse.code, PARSE_ERROR);
        assert_eq!(parse.message, "bad json");
        assert_eq!(parse.data, None);

        let invalid_req = RpcError::invalid_request("bad version");
        assert_eq!(invalid_req.code, INVALID_REQUEST);

        let not_found = RpcError::method_not_found("foo/bar");
        assert_eq!(not_found.code, METHOD_NOT_FOUND);
        assert_eq!(not_found.message, "method not found: foo/bar");

        let invalid_params = RpcError::invalid_params("missing field");
        assert_eq!(invalid_params.code, INVALID_PARAMS);

        let internal = RpcError::internal_error("boom").with_data(json!({ "detail": 42 }));
        assert_eq!(internal.code, INTERNAL_ERROR);
        assert_eq!(internal.data, Some(json!({ "detail": 42 })));
    }

    #[test]
    fn request_and_notification_roundtrip() {
        let req = Request::new(1, "initialize", json!({ "version": 1 }));
        assert!(req.is_valid_version());
        assert_eq!(req.id, Some(json!(1)));

        let encoded = serde_json::to_string(&req).expect("serialize request");
        let decoded: Request = serde_json::from_str(&encoded).expect("deserialize request");
        assert_eq!(decoded, req);

        let req_notification = Request::notification("ping", json!({}));
        assert_eq!(req_notification.id, None);
        let req_notification_json =
            serde_json::to_value(&req_notification).expect("serialize notification");
        assert!(req_notification_json.get("id").is_none());

        let notification = Notification::new("session/update", json!({ "text": "hi" }));
        let notification_encoded =
            serde_json::to_string(&notification).expect("serialize Notification");
        let notification_decoded: Notification =
            serde_json::from_str(&notification_encoded).expect("deserialize Notification");
        assert_eq!(notification_decoded, notification);
    }

    #[test]
    fn response_constructors_roundtrip() {
        let ok = Response::ok(1, json!({ "status": "ok" }));
        assert_eq!(ok.jsonrpc, JSONRPC_VERSION);
        assert_eq!(ok.result, Some(json!({ "status": "ok" })));
        assert_eq!(ok.error, None);

        let ok_json = serde_json::to_value(&ok).expect("serialize ok response");
        assert!(ok_json.get("error").is_none());

        let err = Response::err(Value::Null, RpcError::method_not_found("missing"));
        assert_eq!(err.result, None);
        assert_eq!(err.error.as_ref().map(|e| e.code), Some(METHOD_NOT_FOUND));

        let err_json = serde_json::to_value(&err).expect("serialize err response");
        assert!(err_json.get("result").is_none());
    }

    #[test]
    fn response_into_result_handles_ok_error_and_missing_payload() {
        let ok = Response::ok(1, json!({ "status": "ok" }));
        assert_eq!(ok.into_result(), Ok(json!({ "status": "ok" })));

        let err = Response::err(2, RpcError::invalid_params("bad"));
        assert_eq!(err.into_result(), Err(RpcError::invalid_params("bad")));

        let empty = Response {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: json!(3),
            result: None,
            error: None,
        };
        let missing_err = empty.into_result().expect_err("missing result should fail");
        assert_eq!(missing_err.code, INTERNAL_ERROR);
    }

    #[tokio::test]
    async fn read_line_skips_blank_lines_and_handles_eof() {
        let input = concat!(
            "\n  \r\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n\n"
        )
        .as_bytes();
        let mut reader = BufReader::new(input);

        let first = read_line(&mut reader).await.expect("read first line");
        assert_eq!(
            first.as_deref(),
            Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        );

        let eof = read_line(&mut reader).await.expect("read eof");
        assert_eq!(eof, None);
    }

    #[tokio::test]
    async fn write_message_emits_ndjson_line() {
        let mut buf = Vec::new();
        let req = Request::new(7, "shutdown", json!({}));
        write_message(&mut buf, &req).await.expect("write message");

        let text = String::from_utf8(buf).expect("utf-8");
        assert!(text.ends_with('\n'));
        let decoded: Request = serde_json::from_str(text.trim()).expect("parse written request");
        assert_eq!(decoded, req);
    }

    #[test]
    fn parse_request_validates_json_and_version() {
        let valid =
            parse_request(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).expect("valid request");
        assert_eq!(valid.id, Some(json!(1)));
        assert_eq!(valid.method, "ping");

        let bad_json = parse_request("not json").expect_err("parse error");
        assert_eq!(bad_json.id, Value::Null);
        assert_eq!(bad_json.error.as_ref().map(|e| e.code), Some(PARSE_ERROR));

        let bad_version = parse_request(r#"{"jsonrpc":"1.0","id":9,"method":"ping"}"#)
            .expect_err("invalid version");
        assert_eq!(bad_version.id, json!(9));
        assert_eq!(
            bad_version.error.as_ref().map(|e| e.code),
            Some(INVALID_REQUEST)
        );

        let bad_version_no_id = parse_request(r#"{"jsonrpc":"1.0","method":"ping"}"#)
            .expect_err("invalid version without id");
        assert_eq!(bad_version_no_id.id, Value::Null);
        assert_eq!(
            bad_version_no_id.error.as_ref().map(|e| e.code),
            Some(INVALID_REQUEST)
        );
    }
}
