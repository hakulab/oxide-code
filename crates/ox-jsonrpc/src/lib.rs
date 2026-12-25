//! Protocol-agnostic JSON-RPC 2.0 wire types and NDJSON async framing helpers.

#[cfg(feature = "tokio")]
mod server;
#[cfg(feature = "unix")]
pub mod unix;

#[cfg(feature = "tokio")]
use std::collections::VecDeque;
#[cfg(feature = "tokio")]
use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(feature = "tokio")]
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader,
};

#[cfg(feature = "tokio")]
pub use server::{
    ConcurrentAction, DispatchAction, NotificationSender, PeerHandle, serve_ndjson,
    serve_ndjson_bidirectional, serve_ndjson_concurrent,
};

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

/// LSP-convention JSON-RPC notification method for cancelling an in-flight request.
pub const CANCEL_REQUEST_METHOD: &str = "$/cancelRequest";

/// LSP-convention JSON-RPC error code indicating a request was cancelled before completion.
pub const REQUEST_CANCELLED: i64 = -32800;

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

    /// Constructs a `-32800` request-cancelled error.
    pub fn request_cancelled(message: impl Into<String>) -> Self {
        Self::new(REQUEST_CANCELLED, message)
    }
}

/// Parameters for a `$/cancelRequest` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelRequestParams {
    /// Identifier of the in-flight request to cancel.
    pub id: Value,
}

/// JSON-RPC 2.0 request or notification message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// JSON-RPC version string (`"2.0"`).
    pub jsonrpc: String,
    /// Request identifier (`None` for notifications).
    #[serde(
        default,
        deserialize_with = "deserialize_some_value",
        skip_serializing_if = "Option::is_none"
    )]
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

    /// Constructs a `$/cancelRequest` notification targeting `id`.
    pub fn cancel_request(id: impl Into<Value>) -> Self {
        Self::new(
            CANCEL_REQUEST_METHOD,
            serde_json::json!({ "id": id.into() }),
        )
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
    #[serde(
        default,
        deserialize_with = "deserialize_some_value",
        skip_serializing_if = "Option::is_none"
    )]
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

    /// Serializes `value` into a successful JSON-RPC 2.0 response, falling back to an
    /// [`RpcError::internal_error`] response when serialization fails.
    pub fn ok_serialize<T: Serialize + ?Sized>(id: impl Into<Value>, value: &T) -> Self {
        let id = id.into();
        match serde_json::to_value(value) {
            Ok(result) => Self::ok(id, result),
            Err(err) => Self::err(
                id,
                RpcError::internal_error(format!("failed to serialize response: {err}")),
            ),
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

fn deserialize_some_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

pub(crate) fn parse_json_value(line: &str) -> Result<Value, Box<Response>> {
    serde_json::from_str(line).map_err(|err| {
        Box::new(Response::err(
            Value::Null,
            RpcError::parse_error(format!("invalid JSON-RPC request: {err}")),
        ))
    })
}

/// Parses a single JSON-RPC 2.0 request line, returning an error [`Response`] on invalid JSON
/// (`-32700`), an invalid request object (`-32600`), or a non-`"2.0"` `jsonrpc` version (`-32600`).
pub fn parse_request(line: &str) -> Result<Request, Box<Response>> {
    parse_request_value(parse_json_value(line)?)
}

/// Parses a pre-decoded JSON [`Value`] as a JSON-RPC 2.0 [`Request`], returning an error
/// [`Response`] (`-32600`) with any request `id` preserved on an invalid request object or a
/// non-`"2.0"` `jsonrpc` version.
pub(crate) fn parse_request_value(value: Value) -> Result<Request, Box<Response>> {
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let request: Request = serde_json::from_value(value).map_err(|err| {
        Box::new(Response::err(
            id,
            RpcError::invalid_request(format!("invalid JSON-RPC request: {err}")),
        ))
    })?;

    if !request.is_valid_version() {
        let id = request.id.unwrap_or(Value::Null);
        let version = &request.jsonrpc;
        return Err(Box::new(Response::err(
            id,
            RpcError::invalid_request(format!(
                "unsupported jsonrpc version: expected {JSONRPC_VERSION:?}, got {version:?}"
            )),
        )));
    }

    Ok(request)
}

/// Deserializes JSON-RPC method parameters, returning [`RpcError::invalid_params`] on failure.
pub fn parse_params<T: DeserializeOwned>(method: &str, params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid {method} params: {err}")))
}

/// Deserializes optional JSON-RPC method parameters, returning `T::default()` when `params` is
/// `Value::Null`.
pub fn parse_optional_params<T: DeserializeOwned + Default>(
    method: &str,
    params: Value,
) -> Result<T, RpcError> {
    if params.is_null() {
        return Ok(T::default());
    }
    parse_params(method, params)
}

/// Maximum allowed NDJSON frame size in bytes (64 MiB).
#[cfg(feature = "tokio")]
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Reads the next non-empty NDJSON line from `reader`, returning `Ok(None)` on EOF.
#[cfg(feature = "tokio")]
pub async fn read_line<R>(reader: &mut R) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    read_line_into(reader, &mut buf).await
}

/// Reads the next non-empty NDJSON line from `reader` using a caller-owned byte buffer, returning
/// `Ok(None)` on EOF.
///
/// Frames larger than [`MAX_FRAME_BYTES`] are rejected with [`io::ErrorKind::InvalidData`].
/// Because the remainder of an oversized line up to the next `\n` is not drained before returning,
/// callers must treat the stream as out of sync and close it after an oversized-frame error.
///
/// # Cancel safety
///
/// This function is cancel-safe when the caller preserves `buf` across cancellations (for example
/// inside `tokio::select!`). Partial bytes already consumed from `reader` remain in `buf` and are
/// completed on the next call, and `buf` is only drained once a full line (or EOF) has been read.
#[cfg(feature = "tokio")]
pub async fn read_line_into<R>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    read_line_into_capped(reader, buf, MAX_FRAME_BYTES).await
}

#[cfg(feature = "tokio")]
async fn read_line_into_capped<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let mut hit_eof = false;
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                hit_eof = true;
                break;
            }
            let (to_take, found_newline) = match chunk.iter().position(|&b| b == b'\n') {
                Some(pos) => (pos + 1, true),
                None => (chunk.len(), false),
            };
            if buf.len().saturating_add(to_take) > max_bytes {
                reader.consume(to_take);
                buf.clear();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("JSON-RPC frame exceeds maximum size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&chunk[..to_take]);
            reader.consume(to_take);
            if found_newline {
                break;
            }
        }

        if hit_eof && buf.is_empty() {
            return Ok(None);
        }

        let result = std::str::from_utf8(buf)
            .map(|line| {
                let trimmed = line.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err));
        buf.clear();
        if let Some(line) = result? {
            return Ok(Some(line));
        }
        if hit_eof {
            return Ok(None);
        }
    }
}

/// Serializes `payload` as a single NDJSON line, writes it to `writer`, and flushes.
#[cfg(feature = "tokio")]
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

/// Sends a single JSON-RPC 2.0 [`Request`] over NDJSON, reads the [`Response`] line, and validates
/// that `response.id` matches `req.id`.
///
/// Returns `io::ErrorKind::InvalidData` when `req.id` is `None`, the response is not valid JSON,
/// or `response.id` does not match `req.id`, and `io::ErrorKind::UnexpectedEof` on EOF.
#[cfg(feature = "tokio")]
pub async fn send_request<R, W>(
    reader: &mut R,
    writer: &mut W,
    req: &Request,
) -> io::Result<Response>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let expected_id = req.id.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "JSON-RPC request must include an id",
        )
    })?;
    write_message(writer, req).await?;
    let line = read_line(reader).await?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "connection closed before receiving JSON-RPC response",
        )
    })?;
    let response: Response = serde_json::from_str(&line)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if &response.id != expected_id {
        let actual_id = &response.id;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("JSON-RPC response id mismatch: expected {expected_id}, got {actual_id}"),
        ));
    }
    Ok(response)
}

/// Cancel-safe NDJSON line reader that preserves partial bytes across future cancellation.
///
/// Wraps a [`BufReader`] alongside a persistent byte buffer so callers can cancel
/// [`Self::read_line`] (for example inside `tokio::time::timeout` or `tokio::select!`) and resume
/// reading on the same `LineReader` without losing bytes already consumed from the stream.
#[cfg(feature = "tokio")]
#[derive(Debug)]
pub struct LineReader<R> {
    reader: BufReader<R>,
    buf: Vec<u8>,
    queued: VecDeque<String>,
}

#[cfg(feature = "tokio")]
impl<R> LineReader<R>
where
    R: AsyncRead + Unpin,
{
    /// Creates a new `LineReader` wrapping `reader`.
    pub fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            buf: Vec::new(),
            queued: VecDeque::new(),
        }
    }

    /// Reads the next non-empty NDJSON line, returning `Ok(None)` on EOF.
    ///
    /// Lines queued during an earlier [`call_peer`] are yielded in arrival order before reading
    /// new lines from the underlying stream.
    ///
    /// # Cancel safety
    ///
    /// Partial bytes already consumed from the stream remain buffered inside `self` and are
    /// completed on the next call.
    pub async fn read_line(&mut self) -> io::Result<Option<String>> {
        if let Some(line) = self.queued.pop_front() {
            return Ok(Some(line));
        }
        self.read_raw_line().await
    }

    async fn read_raw_line(&mut self) -> io::Result<Option<String>> {
        read_line_into(&mut self.reader, &mut self.buf).await
    }

    fn enqueue_line(&mut self, line: String) {
        self.queued.push_back(line);
    }

    fn take_queued_cancel(&mut self, watch_id: &Value) -> bool {
        if let Some(pos) = self.queued.iter().position(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|raw| is_cancel_for(&raw, watch_id))
        }) {
            _ = self.queued.remove(pos);
            true
        } else {
            false
        }
    }
}

#[cfg(feature = "tokio")]
fn is_cancel_for(raw: &Value, watch_id: &Value) -> bool {
    raw.get("id").is_none()
        && raw.get("method").and_then(Value::as_str) == Some(CANCEL_REQUEST_METHOD)
        && serde_json::from_value::<CancelRequestParams>(
            raw.get("params").cloned().unwrap_or(Value::Null),
        )
        .is_ok_and(|cancel| cancel.id == *watch_id)
}

/// Sends a JSON-RPC 2.0 request to the peer over NDJSON and awaits the matching [`Response`].
///
/// Interleaved requests and notifications arriving while awaiting the response are queued on
/// `reader` and yielded in FIFO arrival order by subsequent [`LineReader::read_line`] calls
/// (`serve_ndjson` continues to ignore notifications while dispatching requests). Invalid lines
/// and responses for other request IDs are skipped.
///
/// Serialization, I/O, EOF, and result-deserialization failures are returned as
/// [`RpcError::internal_error`], while peer RPC errors are propagated verbatim.
///
/// # Cancel safety
///
/// Because `reader` is a [`LineReader`], cancelling `call_peer` (for example with
/// `tokio::time::timeout`) preserves both any queued interleaved frames and any partial line bytes
/// already read from the stream so subsequent reads on the same [`LineReader`] complete intact.
#[cfg(feature = "tokio")]
pub async fn call_peer<R, W, P, T>(
    reader: &mut LineReader<R>,
    writer: &mut W,
    id: impl Into<Value>,
    method: &str,
    params: &P,
) -> Result<T, RpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    P: Serialize + ?Sized,
    T: DeserializeOwned,
{
    call_peer_inner(reader, writer, id.into(), method, params, None).await
}

/// Sends a JSON-RPC 2.0 request to the peer over NDJSON and awaits the matching [`Response`],
/// watching incoming frames for a `$/cancelRequest` notification targeting `watch_cancel_id`.
///
/// When `$/cancelRequest` matches `watch_cancel_id` (including one already queued on `reader`),
/// sends a `$/cancelRequest` notification for the outbound request `id` if it was sent and
/// returns [`RpcError::request_cancelled`]. Other interleaved requests and notifications remain
/// queued on `reader` for subsequent [`LineReader::read_line`] reads.
#[cfg(feature = "tokio")]
pub async fn call_peer_cancellable<R, W, P, T>(
    reader: &mut LineReader<R>,
    writer: &mut W,
    id: impl Into<Value>,
    method: &str,
    params: &P,
    watch_cancel_id: &Value,
) -> Result<T, RpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    P: Serialize + ?Sized,
    T: DeserializeOwned,
{
    call_peer_inner(
        reader,
        writer,
        id.into(),
        method,
        params,
        Some(watch_cancel_id),
    )
    .await
}

#[cfg(feature = "tokio")]
async fn call_peer_inner<R, W, P, T>(
    reader: &mut LineReader<R>,
    writer: &mut W,
    req_id: Value,
    method: &str,
    params: &P,
    watch_cancel_id: Option<&Value>,
) -> Result<T, RpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    P: Serialize + ?Sized,
    T: DeserializeOwned,
{
    if let Some(watch_id) = watch_cancel_id
        && reader.take_queued_cancel(watch_id)
    {
        return Err(RpcError::request_cancelled(format!("`{method}` cancelled")));
    }

    let params_val = serde_json::to_value(params).map_err(|err| {
        RpcError::internal_error(format!("failed to serialize `{method}` params: {err}"))
    })?;
    let req = Request::new(req_id.clone(), method, params_val);

    write_message(writer, &req).await.map_err(|err| {
        RpcError::internal_error(format!("failed to write `{method}` request: {err}"))
    })?;

    loop {
        let Some(line) = reader.read_raw_line().await.map_err(|err| {
            RpcError::internal_error(format!("failed to read `{method}` response: {err}"))
        })?
        else {
            return Err(RpcError::internal_error(format!(
                "peer closed connection while awaiting `{method}` response"
            )));
        };

        let Ok(raw) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if raw.get("method").is_some() {
            if let Some(watch_id) = watch_cancel_id
                && is_cancel_for(&raw, watch_id)
            {
                let notification = Notification::cancel_request(req_id);
                _ = write_message(writer, &notification).await;
                return Err(RpcError::request_cancelled(format!("`{method}` cancelled")));
            }
            reader.enqueue_line(line);
            continue;
        }
        let Ok(resp) = serde_json::from_value::<Response>(raw) else {
            continue;
        };
        if resp.id != req_id {
            continue;
        }

        let result = resp.into_result()?;
        return serde_json::from_value(result).map_err(|err| {
            RpcError::internal_error(format!("invalid `{method}` result payload: {err}"))
        });
    }
}

pub(crate) fn is_response_value(val: &Value) -> bool {
    val.get("method").is_none() && (val.get("result").is_some() || val.get("error").is_some())
}

/// Returns `true` when `line` parses as a JSON-RPC 2.0 response frame (no `method` field, with
/// `result` or `error`).
#[must_use]
pub fn is_response_frame(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|val| is_response_value(&val))
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    use super::{
        CANCEL_REQUEST_METHOD, CancelRequestParams, INTERNAL_ERROR, INVALID_PARAMS,
        INVALID_REQUEST, JSONRPC_VERSION, Notification, PARSE_ERROR, Request, Response, RpcError,
        parse_optional_params, parse_params, parse_request,
    };

    #[test]
    fn rpc_error_and_cancel_wire_contracts_use_standard_codes() {
        let cases = [
            (
                "parse_error",
                RpcError::parse_error("bad json"),
                -32700,
                "bad json",
            ),
            (
                "invalid_request",
                RpcError::invalid_request("bad version"),
                -32600,
                "bad version",
            ),
            (
                "method_not_found",
                RpcError::method_not_found("foo/bar"),
                -32601,
                "method not found: foo/bar",
            ),
            (
                "invalid_params",
                RpcError::invalid_params("missing field"),
                -32602,
                "missing field",
            ),
            (
                "internal_error",
                RpcError::internal_error("boom"),
                -32603,
                "boom",
            ),
            (
                "request_cancelled",
                RpcError::request_cancelled("cancelled by host"),
                -32800,
                "cancelled by host",
            ),
        ];

        for (name, err, expected_code, expected_message) in cases {
            let encoded = serde_json::to_value(&err).expect("serialize error");
            assert_eq!(
                encoded,
                json!({ "code": expected_code, "message": expected_message }),
                "wire contract mismatch for {name}"
            );
            assert!(
                encoded.get("data").is_none(),
                "omitted data should not serialize for {name}"
            );
        }

        let with_data = RpcError::internal_error("boom").with_data(json!({ "detail": 42 }));
        assert_eq!(
            serde_json::to_value(&with_data).expect("serialize error with data"),
            json!({ "code": -32603, "message": "boom", "data": { "detail": 42 } })
        );

        let params = CancelRequestParams { id: json!(42) };
        let notification = Notification::new(
            CANCEL_REQUEST_METHOD,
            serde_json::to_value(&params).expect("cancel params to value"),
        );
        assert_eq!(
            serde_json::to_value(&notification).expect("serialize cancel notification"),
            json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": { "id": 42 },
            })
        );
        let decoded: CancelRequestParams =
            serde_json::from_value(notification.params.expect("params")).expect("decode params");
        assert_eq!(decoded, params);
    }

    #[test]
    fn wire_messages_roundtrip_and_omit_absent_fields() {
        let req = Request::new(1, "initialize", json!({ "version": 1 }));
        assert!(req.is_valid_version());
        let decoded_req: Request =
            serde_json::from_str(&serde_json::to_string(&req).expect("serialize request"))
                .expect("deserialize request");
        assert_eq!(decoded_req, req);

        let req_notification = Request::notification("ping", json!({}));
        let req_notification_json =
            serde_json::to_value(&req_notification).expect("serialize notification");
        assert!(req_notification_json.get("id").is_none());

        let notification = Notification::new("session/update", json!({ "text": "hi" }));
        let decoded_notification: Notification = serde_json::from_str(
            &serde_json::to_string(&notification).expect("serialize Notification"),
        )
        .expect("deserialize Notification");
        assert_eq!(decoded_notification, notification);

        let ok = Response::ok(1, json!({ "status": "ok" }));
        let ok_json = serde_json::to_value(&ok).expect("serialize ok response");
        assert_eq!(
            ok_json,
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "status": "ok" } })
        );

        let null_result = Response::ok(1, Value::Null);
        let null_result_str = serde_json::to_string(&null_result).expect("serialize null result");
        let decoded_null_result: Response =
            serde_json::from_str(&null_result_str).expect("deserialize null result");
        assert_eq!(decoded_null_result, null_result);
        assert_eq!(decoded_null_result.result, Some(Value::Null));
        assert_eq!(decoded_null_result.into_result(), Ok(Value::Null));

        let null_id_req = Request::new(Value::Null, "ping", json!({}));
        let null_id_str = serde_json::to_string(&null_id_req).expect("serialize null id request");
        let decoded_null_id: Request =
            serde_json::from_str(&null_id_str).expect("deserialize null id request");
        assert_eq!(decoded_null_id, null_id_req);
        assert_eq!(decoded_null_id.id, Some(Value::Null));

        let err = Response::err(Value::Null, RpcError::method_not_found("missing"));
        let err_json = serde_json::to_value(&err).expect("serialize err response");
        assert!(err_json.get("result").is_none());
        assert_eq!(err_json["error"]["code"], json!(-32601));
    }

    #[test]
    fn response_into_result_handles_ok_error_precedence_and_missing_payload() {
        let ok = Response::ok(1, json!({ "status": "ok" }));
        assert_eq!(ok.into_result(), Ok(json!({ "status": "ok" })));

        let err = Response::err(2, RpcError::invalid_params("bad"));
        assert_eq!(err.into_result(), Err(RpcError::invalid_params("bad")));

        let both = Response {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: json!(3),
            result: Some(json!({ "ignored": true })),
            error: Some(RpcError::invalid_request("error wins")),
        };
        assert_eq!(
            both.into_result(),
            Err(RpcError::invalid_request("error wins"))
        );

        let empty = Response {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: json!(4),
            result: None,
            error: None,
        };
        let missing_err = empty.into_result().expect_err("missing result should fail");
        assert_eq!(missing_err.code, INTERNAL_ERROR);
    }

    #[test]
    fn response_ok_serialize_handles_success_and_serialization_error() {
        struct FailingSerialize;

        impl Serialize for FailingSerialize {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("unserializable"))
            }
        }

        let ok = Response::ok_serialize(7, &json!({ "ok": true }));
        assert_eq!(ok, Response::ok(7, json!({ "ok": true })));

        let err = Response::ok_serialize(8, &FailingSerialize);
        assert_eq!(err.id, json!(8));
        assert_eq!(err.result, None);
        let rpc_err = err
            .error
            .expect("serialization failure should return error");
        assert_eq!(rpc_err.code, INTERNAL_ERROR);
        assert!(rpc_err.message.contains("unserializable"));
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

        let missing_method =
            parse_request(r#"{"jsonrpc":"2.0","id":5}"#).expect_err("missing method");
        assert_eq!(missing_method.id, json!(5));
        assert_eq!(
            missing_method.error.as_ref().map(|e| e.code),
            Some(INVALID_REQUEST)
        );

        let non_object = parse_request("[1, 2, 3]").expect_err("non-object json");
        assert_eq!(non_object.id, Value::Null);
        assert_eq!(
            non_object.error.as_ref().map(|e| e.code),
            Some(INVALID_REQUEST)
        );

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

    #[test]
    fn parse_params_and_parse_optional_params_handle_valid_null_and_malformed() {
        #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
        struct SampleParams {
            limit: Option<u32>,
        }

        let parsed_required: SampleParams =
            parse_params("initialize", json!({ "limit": 5 })).expect("valid required params");
        assert_eq!(parsed_required, SampleParams { limit: Some(5) });

        let err_required = parse_params::<SampleParams>("initialize", Value::Null)
            .expect_err("null fails required params");
        assert_eq!(err_required.code, INVALID_PARAMS);
        assert!(err_required.message.contains("invalid initialize params"));

        let defaulted: SampleParams =
            parse_optional_params("initialize", Value::Null).expect("null should use default");
        assert_eq!(defaulted, SampleParams { limit: None });

        let parsed: SampleParams =
            parse_optional_params("initialize", json!({ "limit": 10 })).expect("valid params");
        assert_eq!(parsed, SampleParams { limit: Some(10) });

        let err = parse_optional_params::<SampleParams>("initialize", json!({ "limit": "bad" }))
            .expect_err("malformed params should fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(err.message.contains("invalid initialize params"));
    }
}

#[cfg(all(test, feature = "tokio"))]
mod async_tests {
    use std::io;

    use indoc::indoc;
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use tokio::io::{AsyncWriteExt as _, BufReader};

    use super::{
        CANCEL_REQUEST_METHOD, INTERNAL_ERROR, INVALID_PARAMS, LineReader, REQUEST_CANCELLED,
        Request, Response, call_peer, call_peer_cancellable, read_line, read_line_into,
        read_line_into_capped, send_request, write_message,
    };

    #[tokio::test]
    async fn read_line_skips_blank_lines_and_handles_eof() {
        let input = "\n  \r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n";
        let mut reader = BufReader::new(input.as_bytes());

        let first = read_line(&mut reader).await.expect("read first line");
        assert_eq!(
            first.as_deref(),
            Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        );

        let eof = read_line(&mut reader).await.expect("read eof");
        assert_eq!(eof, None);
    }

    #[tokio::test]
    async fn read_line_into_preserves_partial_bytes_across_cancellation() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();

        // Write first half of a line (including split multi-byte UTF-8 "é" = [0xC3, 0xA9]).
        writer
            .write_all(b"{\"text\":\"caf\xC3")
            .await
            .expect("write first half");

        // Poll read_line_into, then cancel it via select! once partial bytes have been buffered.
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            _ = cancel_tx.send(());
        });
        let cancelled = tokio::select! {
            _ = read_line_into(&mut reader, &mut buf) => false,
            _ = cancel_rx => true,
        };
        assert!(cancelled, "read_line_into should be cancelled mid-line");
        assert!(
            !buf.is_empty(),
            "partial bytes should remain in caller buffer"
        );

        // Send the remaining bytes and complete the line without data loss.
        writer
            .write_all(b"\xA9\"}\n")
            .await
            .expect("write second half");
        let line = read_line_into(&mut reader, &mut buf)
            .await
            .expect("read completed line");
        assert_eq!(line.as_deref(), Some(r#"{"text":"café"}"#));
        assert_eq!(buf, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn read_line_into_handles_unterminated_and_whitespace_only_eof() {
        let mut buf = Vec::new();

        let mut unterminated = BufReader::new(&br#"  {"eof":true}  "#[..]);
        let final_line = read_line_into(&mut unterminated, &mut buf)
            .await
            .expect("read eof line");
        assert_eq!(final_line.as_deref(), Some(r#"{"eof":true}"#));
        assert_eq!(
            read_line_into(&mut unterminated, &mut buf)
                .await
                .expect("eof"),
            None
        );

        let mut whitespace_only = BufReader::new(&b"   \t\r  "[..]);
        assert_eq!(
            read_line_into(&mut whitespace_only, &mut buf)
                .await
                .expect("whitespace-only before EOF should return None"),
            None
        );
        assert_eq!(buf, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn read_line_into_rejects_invalid_utf8_and_clears_buffer() {
        let mut buf = Vec::new();
        let mut reader = BufReader::new(&b"\xFF\xFE\n"[..]);

        let err = read_line_into(&mut reader, &mut buf)
            .await
            .expect_err("invalid UTF-8 should fail");

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(buf, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn read_line_into_capped_rejects_oversized_frames_and_clears_buffer() {
        let mut buf = Vec::new();

        // Exact cap succeeds.
        let mut exact = BufReader::new(&b"12345\n"[..]);
        let line = read_line_into_capped(&mut exact, &mut buf, 6)
            .await
            .expect("frame at exact cap should succeed");
        assert_eq!(line.as_deref(), Some("12345"));
        assert_eq!(buf, Vec::<u8>::new());

        // Oversized frame with newline is rejected.
        let mut too_long = BufReader::new(&b"123456\n"[..]);
        let err = read_line_into_capped(&mut too_long, &mut buf, 6)
            .await
            .expect_err("oversized frame with newline should fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(buf, Vec::<u8>::new());

        // Oversized streaming frame without newline is rejected without unbounded growth.
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut reader = BufReader::new(reader);
        tokio::spawn(async move {
            _ = writer.write_all(b"1234").await;
            _ = writer.write_all(b"5678").await;
        });
        let stream_err = read_line_into_capped(&mut reader, &mut buf, 6)
            .await
            .expect_err("oversized streaming frame should fail");
        assert_eq!(stream_err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(buf, Vec::<u8>::new());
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

    #[tokio::test]
    async fn send_request_roundtrips_matching_response() {
        let (mut client_tx, server_rx) = tokio::io::duplex(1024);
        let (mut server_tx, client_rx) = tokio::io::duplex(1024);
        let mut client_reader = BufReader::new(client_rx);
        let mut server_reader = BufReader::new(server_rx);

        let server = tokio::spawn(async move {
            let line = read_line(&mut server_reader)
                .await
                .expect("read request")
                .expect("request line");
            assert!(line.contains("\"ping\""));
            write_message(&mut server_tx, &Response::ok(1, json!({ "pong": true })))
                .await
                .expect("write response");
        });

        let ok = send_request(
            &mut client_reader,
            &mut client_tx,
            &Request::new(1, "ping", json!({})),
        )
        .await
        .expect("matching response");

        assert_eq!(ok.result, Some(json!({ "pong": true })));
        server.await.expect("server");
    }

    #[tokio::test]
    async fn send_request_rejects_notification_without_id() {
        let mut client_reader = BufReader::new(&b""[..]);
        let mut client_tx = Vec::new();

        let err = send_request(
            &mut client_reader,
            &mut client_tx,
            &Request::notification("notify", json!({})),
        )
        .await
        .expect_err("notification without id should fail");

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            client_tx,
            Vec::<u8>::new(),
            "rejected notification must not be written"
        );
    }

    #[tokio::test]
    async fn send_request_reports_malformed_mismatched_and_eof_responses() {
        let cases = [
            (
                "mismatched id",
                indoc! {r#"
                    {"jsonrpc":"2.0","id":99,"result":{}}
                "#},
                io::ErrorKind::InvalidData,
                "id mismatch",
            ),
            ("invalid json", "not-json\n", io::ErrorKind::InvalidData, ""),
            ("eof", "", io::ErrorKind::UnexpectedEof, "connection closed"),
        ];

        for (name, server_reply, expected_kind, expected_msg) in cases {
            let mut client_reader = BufReader::new(server_reply.as_bytes());
            let mut client_tx = Vec::new();

            let err = send_request(
                &mut client_reader,
                &mut client_tx,
                &Request::new(2, "ping", json!({})),
            )
            .await
            .expect_err("case should fail");

            assert_eq!(err.kind(), expected_kind, "error kind for {name}");
            assert!(
                err.to_string().contains(expected_msg),
                "unexpected error for {name}: {err}"
            );
        }
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct PeerReply {
        content: String,
    }

    #[tokio::test]
    async fn call_peer_roundtrips_matching_response_and_queues_interleaved_requests() {
        let wire_input = indoc! {r#"
            not valid json
            {"jsonrpc":"2.0","method":"notify","params":{}}
            {"jsonrpc":"2.0","id":"cb-1","method":"interleaved/request","params":{}}
            {"jsonrpc":"2.0","id":"other-id","result":{"content":"ignore"}}
            {"jsonrpc":"2.0","id":"cb-1","result":{"content":"matched"}}
        "#};
        let mut reader = LineReader::new(wire_input.as_bytes());
        let mut writer = Vec::new();

        let reply: PeerReply = call_peer(
            &mut reader,
            &mut writer,
            "cb-1",
            "host/complete",
            &json!({ "prompt": "hi" }),
        )
        .await
        .expect("call_peer should return matching response");

        assert_eq!(
            reply,
            PeerReply {
                content: "matched".to_owned(),
            }
        );
        let written: Request = serde_json::from_slice(&writer).expect("written request");
        assert_eq!(written.id, Some(json!("cb-1")));
        assert_eq!(written.method, "host/complete");

        assert_eq!(
            reader.read_line().await.expect("read queued notification"),
            Some(r#"{"jsonrpc":"2.0","method":"notify","params":{}}"#.to_owned())
        );
        assert_eq!(
            reader.read_line().await.expect("read queued request"),
            Some(
                r#"{"jsonrpc":"2.0","id":"cb-1","method":"interleaved/request","params":{}}"#
                    .to_owned()
            )
        );
        assert_eq!(reader.read_line().await.expect("read eof"), None);
    }

    #[tokio::test]
    async fn call_peer_propagates_rpc_errors_and_reports_eof_missing_and_malformed_results() {
        let cases = [
            (
                "peer_rpc_error",
                indoc! {r#"
                    {"jsonrpc":"2.0","id":"cb-1","error":{"code":-32602,"message":"bad prompt"}}
                "#},
                INVALID_PARAMS,
                "bad prompt",
            ),
            ("eof", "", INTERNAL_ERROR, "peer closed connection"),
            (
                "missing_result_after_noise",
                indoc! {r#"
                    not valid json
                    {"jsonrpc":"2.0","id":"other","result":{"content":"ignore"}}
                    {"jsonrpc":"2.0","id":"cb-1"}
                "#},
                INTERNAL_ERROR,
                "missing result payload",
            ),
            (
                "malformed_result",
                indoc! {r#"
                    {"jsonrpc":"2.0","id":"cb-1","result":{"wrong":1}}
                "#},
                INTERNAL_ERROR,
                "invalid `host/complete` result payload",
            ),
        ];

        for (name, wire_input, expected_code, expected_needle) in cases {
            let mut reader = LineReader::new(wire_input.as_bytes());
            let mut writer = Vec::new();

            let err = call_peer::<_, _, _, PeerReply>(
                &mut reader,
                &mut writer,
                "cb-1",
                "host/complete",
                &json!({}),
            )
            .await
            .expect_err("case should fail");

            assert_eq!(err.code, expected_code, "error code for {name}");
            assert!(
                err.message.contains(expected_needle),
                "case `{name}` expected `{expected_needle}` in `{}`",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn call_peer_cancellable_handles_live_cancel_queued_cancel_and_interleaved_frames() {
        let wire_input = indoc! {r#"
            {"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":42}}
        "#};
        let mut reader = LineReader::new(wire_input.as_bytes());
        let mut writer = Vec::new();
        let err = call_peer_cancellable::<_, _, _, PeerReply>(
            &mut reader,
            &mut writer,
            "cb-1",
            "host/complete",
            &json!({ "prompt": "hi" }),
            &json!(42),
        )
        .await
        .expect_err("matching cancel should abort call_peer_cancellable");
        assert_eq!(err.code, REQUEST_CANCELLED);
        let written = String::from_utf8(writer).expect("valid utf-8");
        let lines: Vec<Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid json"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], "cb-1");
        assert_eq!(lines[1]["method"], CANCEL_REQUEST_METHOD);
        assert_eq!(lines[1]["params"]["id"], "cb-1");

        let mixed_input = indoc! {r#"
            {"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":99}}
            {"jsonrpc":"2.0","id":7,"method":"ping","params":{}}
            {"jsonrpc":"2.0","id":"cb-2","result":{"content":"ok"}}
        "#};
        let mut reader = LineReader::new(mixed_input.as_bytes());
        let mut writer = Vec::new();
        let reply: PeerReply = call_peer_cancellable(
            &mut reader,
            &mut writer,
            "cb-2",
            "host/complete",
            &json!({}),
            &json!(42),
        )
        .await
        .expect("non-matching cancel should not abort call");
        assert_eq!(reply.content, "ok");

        let mut writer2 = Vec::new();
        let queued_err = call_peer_cancellable::<_, _, _, PeerReply>(
            &mut reader,
            &mut writer2,
            "cb-3",
            "host/complete",
            &json!({}),
            &json!(99),
        )
        .await
        .expect_err("already-queued cancel should abort immediately");
        assert_eq!(queued_err.code, REQUEST_CANCELLED);
        assert!(
            writer2.is_empty(),
            "queued cancel should not send outbound request"
        );
        assert_eq!(
            reader.read_line().await.expect("read queued ping"),
            Some(r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{}}"#.to_owned())
        );
    }
}
