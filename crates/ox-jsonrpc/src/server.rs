//! Protocol-agnostic NDJSON-RPC 2.0 async server loop and parameter helpers.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
    CANCEL_REQUEST_METHOD, CancelRequestParams, Request, Response, RpcError, parse_request,
    read_line, write_message,
};

/// Action returned by a [`serve_ndjson`] request handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchAction {
    /// Write the response and continue reading requests.
    Reply(Response),
    /// Write the response and exit the server loop cleanly.
    Shutdown(Response),
    /// Do not write a response and continue reading requests.
    Ignore,
}

/// Runs an NDJSON-RPC 2.0 server loop over `reader` and `writer` until EOF or
/// [`DispatchAction::Shutdown`].
///
/// Parse and protocol-version errors are answered automatically with JSON-RPC error responses.
/// Notifications (requests without an `id`) are ignored without invoking `handler`.
pub async fn serve_ndjson<R, W, F>(reader: R, mut writer: W, mut handler: F) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: AsyncFnMut(&mut BufReader<R>, &mut W, Request) -> DispatchAction,
{
    let mut lines = BufReader::new(reader);

    while let Some(line) = read_line(&mut lines).await? {
        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                write_message(&mut writer, &err_resp).await?;
                continue;
            }
        };

        if req.id.is_none() {
            continue;
        }

        match handler(&mut lines, &mut writer, req).await {
            DispatchAction::Reply(resp) => {
                write_message(&mut writer, &resp).await?;
            }

            DispatchAction::Shutdown(resp) => {
                write_message(&mut writer, &resp).await?;
                break;
            }

            DispatchAction::Ignore => {}
        }
    }

    Ok(())
}

/// Action returned by a [`serve_ndjson_concurrent`] request dispatcher.
pub enum ConcurrentAction {
    /// Send the response immediately without spawning a background task.
    Reply(Response),
    /// Cancel all in-flight tasks, drain them, send the response, and exit the server loop.
    Shutdown(Response),
    /// Spawn a concurrent request task tracked by request ID for `$/cancelRequest` routing.
    Spawn(Pin<Box<dyn Future<Output = Response> + Send>>),
    /// Do not write a response and continue reading requests.
    Ignore,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RequestKey {
    Uint(u64),
    Int(i64),
    Str(String),
}

impl RequestKey {
    fn from_value(value: &Value) -> Option<Self> {
        if let Some(u) = value.as_u64() {
            Some(Self::Uint(u))
        } else if let Some(i) = value.as_i64() {
            Some(Self::Int(i))
        } else {
            value.as_str().map(|s| Self::Str(s.to_owned()))
        }
    }
}

type InFlightMap = Arc<StdMutex<HashMap<RequestKey, CancellationToken>>>;

struct InFlightGuard {
    in_flight: InFlightMap,
    key: RequestKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        _ = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// Runs a concurrent NDJSON-RPC 2.0 server loop over `reader` and `writer` with per-request
/// `$/cancelRequest` cancellation and graceful shutdown draining.
///
/// Parse and protocol-version errors are answered automatically. `$/cancelRequest` notifications
/// cancel the [`CancellationToken`] associated with the matching in-flight request ID, while other
/// notifications are ignored.
///
/// On EOF or [`ConcurrentAction::Shutdown`], all in-flight request tokens are cancelled and tasks
/// are drained up to `drain_timeout` before aborting stragglers and flushing queued responses.
pub async fn serve_ndjson_concurrent<R, W, F>(
    reader: R,
    mut writer: W,
    drain_timeout: Duration,
    mut handler: F,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    F: FnMut(Request, CancellationToken) -> ConcurrentAction,
{
    let mut lines = BufReader::new(reader);
    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Response>();
    let writer_task = tokio::spawn(async move {
        while let Some(response) = writer_rx.recv().await {
            write_message(&mut writer, &response).await?;
        }
        Ok::<(), io::Error>(())
    });

    let in_flight: InFlightMap = Arc::new(StdMutex::new(HashMap::new()));
    let mut tasks = JoinSet::new();

    loop {
        while tasks.try_join_next().is_some() {}

        let Some(line) = read_line(&mut lines).await? else {
            break;
        };

        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                _ = writer_tx.send(err_resp);
                continue;
            }
        };

        let Some(ref id) = req.id else {
            if req.method == CANCEL_REQUEST_METHOD
                && let Ok(params) =
                    serde_json::from_value::<CancelRequestParams>(req.params.unwrap_or(Value::Null))
                && let Some(key) = RequestKey::from_value(&params.id)
                && let Some(token) = in_flight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&key)
                    .cloned()
            {
                token.cancel();
            }
            continue;
        };

        let key = RequestKey::from_value(id);
        let cancel = CancellationToken::new();

        match handler(req, cancel.clone()) {
            ConcurrentAction::Reply(resp) => {
                _ = writer_tx.send(resp);
            }

            ConcurrentAction::Shutdown(resp) => {
                cancel_all(&in_flight);
                drain_tasks(&mut tasks, drain_timeout).await;
                _ = writer_tx.send(resp);
                break;
            }

            ConcurrentAction::Spawn(fut) => {
                if let Some(ref k) = key {
                    _ = in_flight
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(k.clone(), cancel);
                }
                let task_in_flight = Arc::clone(&in_flight);
                let task_writer = writer_tx.clone();
                _ = tasks.spawn(async move {
                    let guard = key.map(|k| InFlightGuard {
                        in_flight: task_in_flight,
                        key: k,
                    });
                    let response = fut.await;
                    drop(guard);
                    _ = task_writer.send(response);
                });
            }

            ConcurrentAction::Ignore => {}
        }
    }

    cancel_all(&in_flight);
    drain_tasks(&mut tasks, drain_timeout).await;
    drop(writer_tx);
    writer_task
        .await
        .map_err(|err| io::Error::other(format!("writer task panicked: {err}")))??;

    Ok(())
}

fn cancel_all(in_flight: &InFlightMap) {
    let tokens: Vec<CancellationToken> = in_flight
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    for token in tokens {
        token.cancel();
    }
}

async fn drain_tasks(tasks: &mut JoinSet<()>, timeout: Duration) {
    if tokio::time::timeout(timeout, async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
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
    serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid {method} params: {err}")))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use indoc::indoc;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tokio::io::{AsyncWriteExt as _, BufReader};

    use super::{
        ConcurrentAction, DispatchAction, parse_optional_params, serve_ndjson,
        serve_ndjson_concurrent,
    };
    use crate::{
        CANCEL_REQUEST_METHOD, INVALID_PARAMS, Notification, PARSE_ERROR, REQUEST_CANCELLED,
        Request, Response, RpcError, read_line, write_message,
    };

    #[tokio::test]
    async fn serve_ndjson_exits_cleanly_on_eof() {
        let input = indoc! {r#"
            {"jsonrpc":"2.0","id":1,"method":"ping"}
        "#};
        let mut output = Vec::new();

        serve_ndjson(
            input.as_bytes(),
            &mut output,
            async |_lines, _writer, req| {
                let id = req.id.expect("request should have id");
                DispatchAction::Reply(Response::ok(id, json!({ "pong": true })))
            },
        )
        .await
        .expect("serve_ndjson should exit cleanly on EOF");

        let resp: Response =
            serde_json::from_slice(&output).expect("output should be a valid response");
        assert_eq!(resp.id, json!(1));
        assert_eq!(resp.result, Some(json!({ "pong": true })));
    }

    #[tokio::test]
    async fn serve_ndjson_handles_parse_error_notifications_reply_ignore_and_shutdown() {
        let input = indoc! {r#"
            not valid json
            {"jsonrpc":"2.0","method":"notify","params":{}}
            {"jsonrpc":"2.0","id":1,"method":"ignore","params":{}}
            {"jsonrpc":"2.0","id":2,"method":"echo","params":{"x":42}}
            {"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}
            {"jsonrpc":"2.0","id":4,"method":"echo","params":{"x":99}}
        "#};
        let mut output = Vec::new();
        let mut seen_methods = Vec::new();

        serve_ndjson(
            input.as_bytes(),
            &mut output,
            async |_lines, _writer, req| {
                seen_methods.push(req.method.clone());
                let id = req.id.expect("serve_ndjson filters notifications");
                match req.method.as_str() {
                    "ignore" => DispatchAction::Ignore,
                    "echo" => {
                        DispatchAction::Reply(Response::ok(id, req.params.unwrap_or(Value::Null)))
                    }
                    "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),
                    other => panic!("unexpected method: {other}"),
                }
            },
        )
        .await
        .expect("serve_ndjson should succeed");

        assert_eq!(seen_methods, vec!["ignore", "echo", "shutdown"]);

        let responses: Vec<Response> = String::from_utf8(output)
            .expect("output should be UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("line should be valid response"))
            .collect();
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0].id, Value::Null);
        assert_eq!(
            responses[0].error.as_ref().map(|e| e.code),
            Some(PARSE_ERROR)
        );
        assert_eq!(responses[1].id, json!(2));
        assert_eq!(responses[1].result, Some(json!({ "x": 42 })));
        assert_eq!(responses[2].id, json!(3));
        assert_eq!(responses[2].result, Some(json!({})));
    }

    async fn read_response<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Response {
        let line = read_line(reader).await.expect("read").expect("line");
        serde_json::from_str(&line).expect("parse response")
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_dispatches_concurrently_cancels_and_drains_on_shutdown() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            |req, cancel| {
                let id = req.id.expect("request should have id");
                match req.method.as_str() {
                    "slow" => ConcurrentAction::Spawn(Box::pin(async move {
                        cancel.cancelled().await;
                        Response::err(id, RpcError::request_cancelled("cancelled"))
                    })),
                    "fast" => ConcurrentAction::Reply(Response::ok(id, json!({ "fast": true }))),
                    "ignore" => ConcurrentAction::Ignore,
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        client_write
            .write_all(b"not-json\n")
            .await
            .expect("write invalid json");
        let parse_err = read_response(&mut client_lines).await;
        assert_eq!(parse_err.error.as_ref().map(|e| e.code), Some(PARSE_ERROR));

        write_message(
            &mut client_write,
            &Request::new("slow-1", "slow", json!({})),
        )
        .await
        .expect("write slow");
        write_message(&mut client_write, &Request::new(2, "fast", json!({})))
            .await
            .expect("write fast");

        let fast_resp = read_response(&mut client_lines).await;
        assert_eq!(fast_resp.id, json!(2));
        assert_eq!(fast_resp.result, Some(json!({ "fast": true })));

        write_message(
            &mut client_write,
            &Notification::new(CANCEL_REQUEST_METHOD, json!({ "id": "slow-1" })),
        )
        .await
        .expect("write cancel");

        let cancel_resp = read_response(&mut client_lines).await;
        assert_eq!(cancel_resp.id, json!("slow-1"));
        assert_eq!(
            cancel_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        write_message(&mut client_write, &Request::new(3, "slow", json!({})))
            .await
            .expect("write second slow");
        write_message(&mut client_write, &Request::new(4, "shutdown", json!({})))
            .await
            .expect("write shutdown");

        let first_shutdown_line = read_response(&mut client_lines).await;
        let second_shutdown_line = read_response(&mut client_lines).await;

        assert_eq!(first_shutdown_line.id, json!(3));
        assert_eq!(
            first_shutdown_line.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );
        assert_eq!(second_shutdown_line.id, json!(4));
        assert_eq!(second_shutdown_line.result, Some(json!({})));

        server.await.expect("join server").expect("server ok");
    }

    #[test]
    fn parse_optional_params_handles_null_valid_and_malformed() {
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

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    struct SampleParams {
        limit: Option<u32>,
    }
}
