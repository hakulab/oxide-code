//! Protocol-agnostic NDJSON-RPC 2.0 async server loops.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
    CANCEL_REQUEST_METHOD, CancelRequestParams, JSONRPC_VERSION, LineReader, Notification, Request,
    Response, RpcError, is_response_value, parse_json_value, parse_request_value, write_message,
};

fn lock_unpoisoned<T: ?Sized>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum IncomingFrame {
    Request(Request),
    Response(Response),
    Ignore,
    Error(Box<Response>),
}

fn parse_incoming_frame(line: &str) -> IncomingFrame {
    let value = match parse_json_value(line) {
        Ok(value) => value,
        Err(err_resp) => return IncomingFrame::Error(err_resp),
    };
    if is_response_value(&value) {
        return match serde_json::from_value::<Response>(value) {
            Ok(resp) => IncomingFrame::Response(resp),
            Err(_) => IncomingFrame::Ignore,
        };
    }
    match parse_request_value(value) {
        Ok(req) => IncomingFrame::Request(req),
        Err(err_resp) => IncomingFrame::Error(err_resp),
    }
}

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
/// Notifications (requests without an `id`) and stray JSON-RPC response frames (such as late
/// replies to timed-out peer calls) are ignored without invoking `handler`.
pub async fn serve_ndjson<R, W, F>(reader: R, mut writer: W, mut handler: F) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: AsyncFnMut(&mut W, Request) -> DispatchAction,
{
    let mut lines = LineReader::new(reader);

    while let Some(line) = lines.read_line().await? {
        let req = match parse_incoming_frame(&line) {
            IncomingFrame::Request(req) => req,
            IncomingFrame::Response(_) | IncomingFrame::Ignore => continue,
            IncomingFrame::Error(err_resp) => {
                write_message(&mut writer, &err_resp).await?;
                continue;
            }
        };

        if req.id.is_none() {
            continue;
        }

        match handler(&mut writer, req).await {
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

/// Cloneable handle for sending out-of-band JSON-RPC 2.0 notifications through a
/// [`serve_ndjson_concurrent`] writer loop.
#[derive(Debug, Clone)]
pub struct NotificationSender {
    tx: mpsc::UnboundedSender<OutboundFrame>,
}

impl NotificationSender {
    /// Queues a JSON-RPC 2.0 notification for delivery on the server's NDJSON writer stream.
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] if the server writer loop has already exited.
    pub fn send(&self, method: impl Into<String>, params: Option<Value>) -> io::Result<()> {
        send_notification_frame(&self.tx, method, params)
    }

    /// Serializes `params` as JSON and queues a JSON-RPC 2.0 notification on the server's NDJSON
    /// writer stream.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `params` cannot be serialized, or
    /// [`io::ErrorKind::BrokenPipe`] if the server writer loop has already exited.
    pub fn send_serialize<P: Serialize + ?Sized>(
        &self,
        method: impl Into<String>,
        params: &P,
    ) -> io::Result<()> {
        send_serialized_notification_frame(&self.tx, method, params)
    }
}

fn send_notification_frame(
    tx: &mpsc::UnboundedSender<OutboundFrame>,
    method: impl Into<String>,
    params: Option<Value>,
) -> io::Result<()> {
    let notification = Notification {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        method: method.into(),
        params,
    };
    tx.send(OutboundFrame::Notification(notification))
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "notification writer closed"))
}

fn send_serialized_notification_frame<P: Serialize + ?Sized>(
    tx: &mpsc::UnboundedSender<OutboundFrame>,
    method: impl Into<String>,
    params: &P,
) -> io::Result<()> {
    let value = serde_json::to_value(params)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    send_notification_frame(tx, method, Some(value))
}

enum OutboundFrame {
    Request(Request),
    Response(Response),
    Notification(Notification),
    Close,
}

type PendingCallbackMap = Arc<StdMutex<HashMap<RequestKey, oneshot::Sender<Response>>>>;

/// Cloneable handle for sending out-of-band notifications and concurrent bidirectional JSON-RPC
/// 2.0 requests through a [`serve_ndjson_bidirectional`] server loop.
#[derive(Debug, Clone)]
pub struct PeerHandle {
    tx: mpsc::UnboundedSender<OutboundFrame>,
    pending: PendingCallbackMap,
    next_id: Arc<AtomicU64>,
    id_prefix: Arc<str>,
}

impl PeerHandle {
    /// Returns a [`NotificationSender`] sharing this handle's outbound writer stream.
    #[must_use]
    pub fn notifications(&self) -> NotificationSender {
        NotificationSender {
            tx: self.tx.clone(),
        }
    }

    /// Queues a JSON-RPC 2.0 notification for delivery on the server's NDJSON writer stream.
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] if the server writer loop has already exited.
    pub fn send_notification(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> io::Result<()> {
        send_notification_frame(&self.tx, method, params)
    }

    /// Serializes `params` as JSON and queues a JSON-RPC 2.0 notification on the server's NDJSON
    /// writer stream.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `params` cannot be serialized, or
    /// [`io::ErrorKind::BrokenPipe`] if the server writer loop has already exited.
    pub fn send_notification_serialize<P: Serialize + ?Sized>(
        &self,
        method: impl Into<String>,
        params: &P,
    ) -> io::Result<()> {
        send_serialized_notification_frame(&self.tx, method, params)
    }

    /// Sends a JSON-RPC 2.0 request to the peer and awaits the matching [`Response`].
    ///
    /// Multiple tasks may invoke [`Self::call`] concurrently, with responses routed by request ID.
    /// When `cancel` fires or the returned future is dropped before a response arrives, the
    /// pending entry is removed and a best-effort `$/cancelRequest` notification is queued.
    pub async fn call<P, T>(
        &self,
        method: &str,
        params: &P,
        cancel: Option<&CancellationToken>,
    ) -> Result<T, RpcError>
    where
        P: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RpcError::request_cancelled(format!("`{method}` cancelled")));
        }

        let params_val = serde_json::to_value(params).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize `{method}` params: {err}"))
        })?;

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let wire_id = format!("{}-{seq}", self.id_prefix);
        let key = RequestKey::Str(wire_id.clone());
        let req_id = Value::String(wire_id);

        let (resp_tx, resp_rx) = oneshot::channel();
        _ = lock_unpoisoned(&self.pending).insert(key.clone(), resp_tx);
        let mut guard = PendingCallbackGuard {
            pending: Arc::clone(&self.pending),
            tx: self.tx.clone(),
            key,
            req_id: req_id.clone(),
            completed: false,
        };

        let req = Request::new(req_id, method, params_val);
        if self.tx.send(OutboundFrame::Request(req)).is_err() {
            guard.completed = true;
            return Err(RpcError::internal_error(format!(
                "failed to write `{method}` request: peer writer closed"
            )));
        }

        let resp = tokio::select! {
            biased;
            () = cancelled_or_pending(cancel) => {
                return Err(RpcError::request_cancelled(format!("`{method}` cancelled")));
            }
            res = resp_rx => {
                guard.completed = true;
                match res {
                    Ok(resp) => resp,
                    Err(_) => {
                        return Err(RpcError::internal_error(format!(
                            "peer closed connection while awaiting `{method}` response"
                        )));
                    }
                }
            }
        };

        let result = resp.into_result()?;
        serde_json::from_value(result).map_err(|err| {
            RpcError::internal_error(format!("invalid `{method}` result payload: {err}"))
        })
    }
}

struct PendingCallbackGuard {
    pending: PendingCallbackMap,
    tx: mpsc::UnboundedSender<OutboundFrame>,
    key: RequestKey,
    req_id: Value,
    completed: bool,
}

impl Drop for PendingCallbackGuard {
    fn drop(&mut self) {
        _ = lock_unpoisoned(&self.pending).remove(&self.key);
        if !self.completed {
            _ = self
                .tx
                .send(OutboundFrame::Notification(Notification::cancel_request(
                    self.req_id.clone(),
                )));
        }
    }
}

async fn cancelled_or_pending(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Action returned by a concurrent or bidirectional NDJSON request dispatcher.
pub enum ConcurrentAction {
    /// Send the response immediately without spawning a background task.
    Reply(Response),
    /// Cancel all in-flight tasks, drain them, send the response, and exit the server loop.
    Shutdown(Response),
    /// Cancel and drain all in-flight tasks, await a cleanup future to produce the shutdown
    /// response while notifications can still be flushed, send it, and exit the server loop.
    ShutdownAsync(Pin<Box<dyn Future<Output = Response> + Send>>),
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

#[derive(Debug, Default)]
struct InFlightState {
    entries: HashMap<RequestKey, (u64, CancellationToken)>,
    next_generation: u64,
}

/// Generation-guarded registry of in-flight JSON-RPC requests keyed by wire ID.
///
/// Tracks active [`CancellationToken`]s for `$/cancelRequest` routing without letting a finishing
/// older request evict a newer request that reused the same ID.
#[derive(Debug, Default, Clone)]
pub struct InFlightRequests {
    state: Arc<StdMutex<InFlightState>>,
}

impl InFlightRequests {
    /// Creates an empty in-flight request registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `cancel` under JSON-RPC request `id`, returning a guard that removes the entry on
    /// drop unless superseded by a newer request with the same ID.
    ///
    /// Returns `None` when `id` is not a JSON integer or string.
    #[must_use]
    pub fn track(&self, id: &Value, cancel: CancellationToken) -> Option<InFlightGuard> {
        let key = RequestKey::from_value(id)?;
        let mut state = lock_unpoisoned(&self.state);
        let generation = state.next_generation;
        state.next_generation = state.next_generation.wrapping_add(1);
        _ = state.entries.insert(key.clone(), (generation, cancel));
        Some(InFlightGuard {
            state: Arc::clone(&self.state),
            key,
            generation,
        })
    }

    /// Cancels the in-flight request matching `id`, returning `true` when an entry was found.
    pub fn cancel_id(&self, id: &Value) -> bool {
        let Some(key) = RequestKey::from_value(id) else {
            return false;
        };
        let token = lock_unpoisoned(&self.state)
            .entries
            .get(&key)
            .map(|(_, token)| token.clone());
        let Some(token) = token else {
            return false;
        };
        token.cancel();
        true
    }

    /// Parses [`CancelRequestParams`] from `params` and cancels the matching in-flight request,
    /// returning `true` when a tracked entry was cancelled.
    pub fn cancel_from_params(&self, params: Value) -> bool {
        serde_json::from_value::<CancelRequestParams>(params)
            .is_ok_and(|cancel_params| self.cancel_id(&cancel_params.id))
    }
}

/// Scope guard returned by [`InFlightRequests::track`] that unregisters the tracked request on
/// drop.
#[derive(Debug)]
pub struct InFlightGuard {
    state: Arc<StdMutex<InFlightState>>,
    key: RequestKey,
    generation: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut state = lock_unpoisoned(&self.state);
        if state
            .entries
            .get(&self.key)
            .is_some_and(|(entry_gen, _)| *entry_gen == self.generation)
        {
            _ = state.entries.remove(&self.key);
        }
    }
}

enum PendingShutdown {
    Sync(Response),
    Async(Pin<Box<dyn Future<Output = Response> + Send>>),
}

/// Runs a concurrent NDJSON-RPC 2.0 server loop over `reader` and `writer` with per-request
/// `$/cancelRequest` cancellation, out-of-band notifications, and graceful shutdown draining.
///
/// Parse and protocol-version errors are answered automatically, while stray JSON-RPC response
/// frames are ignored. `$/cancelRequest` notifications cancel the [`CancellationToken`] associated
/// with the matching in-flight request ID, while other notifications are ignored. Each request
/// invocation receives a shared [`NotificationSender`] that handlers or spawned tasks can clone to
/// emit out-of-band JSON-RPC 2.0 notifications on the server's writer stream.
///
/// On EOF, read error, [`ConcurrentAction::Shutdown`], or [`ConcurrentAction::ShutdownAsync`], all
/// in-flight request tokens are cancelled and tasks are drained up to `drain_timeout` before
/// aborting stragglers. For [`ConcurrentAction::ShutdownAsync`], the cleanup future is then awaited
/// while the writer loop is still open so it can emit final notifications before its response is
/// sent. Finally, the writer loop is closed and queued frames are flushed.
pub async fn serve_ndjson_concurrent<R, W, F>(
    reader: R,
    writer: W,
    drain_timeout: Duration,
    mut handler: F,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    F: FnMut(Request, CancellationToken, &NotificationSender) -> ConcurrentAction,
{
    serve_ndjson_loop(
        reader,
        writer,
        drain_timeout,
        None,
        |req, cancel, notifications, _| handler(req, cancel, notifications),
    )
    .await
}

/// Runs a concurrent bidirectional NDJSON-RPC 2.0 server loop over `reader` and `writer`.
///
/// Extends [`serve_ndjson_concurrent`] by routing incoming JSON-RPC response frames back to
/// concurrent [`PeerHandle::call`] futures keyed by request ID, using `callback_id_prefix` to
/// generate unique outbound request IDs (`"<prefix>-<seq>"`).
///
/// On EOF, read error, [`ConcurrentAction::Shutdown`], or [`ConcurrentAction::ShutdownAsync`],
/// pending outbound callbacks are dropped before draining in-flight request tasks so blocked
/// handlers wake immediately.
pub async fn serve_ndjson_bidirectional<R, W, F>(
    reader: R,
    writer: W,
    drain_timeout: Duration,
    callback_id_prefix: impl Into<Arc<str>>,
    mut handler: F,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    F: FnMut(Request, CancellationToken, &PeerHandle) -> ConcurrentAction,
{
    serve_ndjson_loop(
        reader,
        writer,
        drain_timeout,
        Some(callback_id_prefix.into()),
        |req, cancel, _, peer| {
            let peer = peer.expect("bidirectional loop always constructs PeerHandle");
            handler(req, cancel, peer)
        },
    )
    .await
}

struct ServerLoopState {
    shutdown_token: CancellationToken,
    pending_callbacks: Option<PendingCallbackMap>,
    in_flight: InFlightRequests,
    tasks: JoinSet<()>,
    writer_tx: mpsc::UnboundedSender<OutboundFrame>,
    writer_task: tokio::task::JoinHandle<io::Result<()>>,
    drain_timeout: Duration,
}

async fn serve_ndjson_loop<R, W, F>(
    reader: R,
    writer: W,
    drain_timeout: Duration,
    callback_id_prefix: Option<Arc<str>>,
    mut handler: F,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    F: FnMut(
        Request,
        CancellationToken,
        &NotificationSender,
        Option<&PeerHandle>,
    ) -> ConcurrentAction,
{
    let mut lines = LineReader::new(reader);
    let (writer_tx, writer_rx) = mpsc::unbounded_channel::<OutboundFrame>();
    let notifications = NotificationSender {
        tx: writer_tx.clone(),
    };
    let (pending_callbacks, peer_handle) = build_peer_handle(&writer_tx, callback_id_prefix);
    let mut state = ServerLoopState {
        shutdown_token: CancellationToken::new(),
        pending_callbacks,
        in_flight: InFlightRequests::new(),
        tasks: JoinSet::new(),
        writer_tx,
        writer_task: spawn_writer_task(writer, writer_rx),
        drain_timeout,
    };

    let mut pending_shutdown = None;
    let mut read_err = None;

    loop {
        while state.tasks.try_join_next().is_some() {}
        if state.writer_tx.is_closed() {
            break;
        }

        let line = tokio::select! {
            biased;
            () = state.writer_tx.closed() => break,
            res = lines.read_line() => match res {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(err) => {
                    read_err = Some(err);
                    break;
                }
            }
        };

        let req = match parse_incoming_frame(&line) {
            IncomingFrame::Request(req) => req,
            IncomingFrame::Response(resp) => {
                if let Some(pending) = &state.pending_callbacks {
                    route_callback_response(pending, resp);
                }
                continue;
            }
            IncomingFrame::Ignore => continue,
            IncomingFrame::Error(err_resp) => {
                _ = state.writer_tx.send(OutboundFrame::Response(*err_resp));
                continue;
            }
        };

        let Some(id) = req.id.clone() else {
            if req.method == CANCEL_REQUEST_METHOD {
                _ = state
                    .in_flight
                    .cancel_from_params(req.params.unwrap_or(Value::Null));
            }
            continue;
        };

        let cancel = state.shutdown_token.child_token();

        match handler(req, cancel.clone(), &notifications, peer_handle.as_ref()) {
            ConcurrentAction::Reply(resp) => {
                _ = state.writer_tx.send(OutboundFrame::Response(resp));
            }

            ConcurrentAction::Shutdown(resp) => {
                pending_shutdown = Some(PendingShutdown::Sync(resp));
                break;
            }

            ConcurrentAction::ShutdownAsync(fut) => {
                pending_shutdown = Some(PendingShutdown::Async(fut));
                break;
            }

            ConcurrentAction::Spawn(fut) => {
                let guard = state.in_flight.track(&id, cancel);
                let task_writer = state.writer_tx.clone();
                _ = state.tasks.spawn(async move {
                    let response = fut.await;
                    drop(guard);
                    _ = task_writer.send(OutboundFrame::Response(response));
                });
            }

            ConcurrentAction::Ignore => {}
        }
    }

    drop(peer_handle);
    drop(notifications);
    finish_shutdown(state, pending_shutdown, read_err).await
}

fn build_peer_handle(
    writer_tx: &mpsc::UnboundedSender<OutboundFrame>,
    callback_id_prefix: Option<Arc<str>>,
) -> (Option<PendingCallbackMap>, Option<PeerHandle>) {
    match callback_id_prefix {
        Some(id_prefix) => {
            let pending: PendingCallbackMap = Arc::new(StdMutex::new(HashMap::new()));
            let handle = PeerHandle {
                tx: writer_tx.clone(),
                pending: Arc::clone(&pending),
                next_id: Arc::new(AtomicU64::new(1)),
                id_prefix,
            };
            (Some(pending), Some(handle))
        }
        None => (None, None),
    }
}

fn spawn_writer_task<W>(
    mut writer: W,
    mut writer_rx: mpsc::UnboundedReceiver<OutboundFrame>,
) -> tokio::task::JoinHandle<io::Result<()>>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(frame) = writer_rx.recv().await {
            match frame {
                OutboundFrame::Request(request) => write_message(&mut writer, &request).await?,
                OutboundFrame::Response(response) => write_message(&mut writer, &response).await?,
                OutboundFrame::Notification(notification) => {
                    write_message(&mut writer, &notification).await?;
                }
                OutboundFrame::Close => break,
            }
        }
        Ok(())
    })
}

fn route_callback_response(pending: &PendingCallbackMap, resp: Response) {
    if let Some(key) = RequestKey::from_value(&resp.id)
        && let Some(tx) = lock_unpoisoned(pending).remove(&key)
    {
        _ = tx.send(resp);
    }
}

async fn finish_shutdown(
    mut state: ServerLoopState,
    pending_shutdown: Option<PendingShutdown>,
    read_err: Option<io::Error>,
) -> io::Result<()> {
    state.shutdown_token.cancel();
    if let Some(pending) = &state.pending_callbacks {
        lock_unpoisoned(pending).clear();
    }
    drain_tasks(&mut state.tasks, state.drain_timeout).await;
    match pending_shutdown {
        Some(PendingShutdown::Sync(resp)) => {
            _ = state.writer_tx.send(OutboundFrame::Response(resp));
        }
        Some(PendingShutdown::Async(fut)) => {
            let resp = fut.await;
            _ = state.writer_tx.send(OutboundFrame::Response(resp));
        }
        None => {}
    }
    _ = state.writer_tx.send(OutboundFrame::Close);
    drop(state.writer_tx);
    let write_res = state
        .writer_task
        .await
        .map_err(|err| io::Error::other(format!("writer task panicked: {err}")))?;

    if let Some(err) = read_err {
        return Err(err);
    }
    write_res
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use indoc::indoc;
    use serde_json::{Value, json};
    use tokio::io::{AsyncWriteExt as _, BufReader};

    use super::{
        ConcurrentAction, DispatchAction, InFlightRequests, serve_ndjson,
        serve_ndjson_bidirectional, serve_ndjson_concurrent,
    };
    use crate::{
        CANCEL_REQUEST_METHOD, Notification, PARSE_ERROR, REQUEST_CANCELLED, Request, Response,
        RpcError, read_line, write_message,
    };

    #[tokio::test]
    async fn serve_ndjson_exits_cleanly_on_eof() {
        let input = indoc! {r#"
            {"jsonrpc":"2.0","id":1,"method":"ping"}
        "#};
        let mut output = Vec::new();

        serve_ndjson(input.as_bytes(), &mut output, async |_writer, req| {
            let id = req.id.expect("request should have id");
            DispatchAction::Reply(Response::ok(id, json!({ "pong": true })))
        })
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
            {"jsonrpc":"2.0","id":"late-cb","result":{"ignored":true}}
            {"jsonrpc":"2.0","id":"late-err","error":{"code":-32603,"message":"late"}}
            {"jsonrpc":"2.0","method":"notify","params":{}}
            {"jsonrpc":"2.0","id":1,"method":"ignore","params":{}}
            {"jsonrpc":"2.0","id":2,"method":"echo","params":{"x":42}}
            {"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}
            {"jsonrpc":"2.0","id":4,"method":"echo","params":{"x":99}}
        "#};
        let mut output = Vec::new();
        let mut seen_methods = Vec::new();

        serve_ndjson(input.as_bytes(), &mut output, async |_writer, req| {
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
        })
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
            |req, cancel, _notifications| {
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
            &Response::ok("stray-cb", json!({ "ignored": true })),
        )
        .await
        .expect("write stray response");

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

    #[tokio::test]
    async fn serve_ndjson_concurrent_interleaves_notifications_and_closes_cleanly() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let (sender_tx, sender_rx) = tokio::sync::oneshot::channel();
        let mut sender_tx = Some(sender_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, _cancel, notifications| {
                let id = req.id.expect("request should have id");
                match req.method.as_str() {
                    "start" => {
                        if let Some(tx) = sender_tx.take() {
                            _ = tx.send(notifications.clone());
                        }
                        let task_notifications = notifications.clone();
                        ConcurrentAction::Spawn(Box::pin(async move {
                            task_notifications
                                .send("task/started", Some(json!({ "task_id": "t1" })))
                                .expect("send started");
                            task_notifications
                                .send("task/ping", None)
                                .expect("send ping without params");
                            Response::ok(id, json!({ "started": true }))
                        }))
                    }
                    "echo" => ConcurrentAction::Reply(Response::ok(id, json!({ "ok": true }))),
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        write_message(&mut client_write, &Request::new(1, "start", json!({})))
            .await
            .expect("write start");
        write_message(&mut client_write, &Request::new(2, "echo", json!({})))
            .await
            .expect("write echo");

        let external_sender = sender_rx.await.expect("receive cloned NotificationSender");
        external_sender
            .send(
                "task/output",
                Some(json!({ "task_id": "t1", "chunk": "hi" })),
            )
            .expect("send out-of-band notification");

        let mut responses = Vec::new();
        let mut notifications = Vec::new();
        for _ in 0..5 {
            let line = read_line(&mut client_lines)
                .await
                .expect("read frame")
                .expect("non-eof frame");
            let value: Value = serde_json::from_str(&line).expect("valid JSON line");
            if value.get("id").is_some() {
                responses.push(serde_json::from_value::<Response>(value).expect("parse response"));
            } else {
                notifications
                    .push(serde_json::from_value::<Notification>(value).expect("parse note"));
            }
        }

        assert_eq!(responses.len(), 2);
        assert!(responses.iter().any(|r| r.id == json!(1)));
        assert!(responses.iter().any(|r| r.id == json!(2)));
        assert_eq!(notifications.len(), 3);
        assert!(notifications.iter().any(|n| {
            n.method == "task/started" && n.params == Some(json!({ "task_id": "t1" }))
        }));
        assert!(
            notifications
                .iter()
                .any(|n| n.method == "task/ping" && n.params.is_none())
        );
        assert!(notifications.iter().any(|n| {
            n.method == "task/output" && n.params == Some(json!({ "task_id": "t1", "chunk": "hi" }))
        }));

        // Shutdown must complete without hanging even while external_sender is still alive.
        write_message(&mut client_write, &Request::new(3, "shutdown", json!({})))
            .await
            .expect("write shutdown");
        let shutdown_resp = read_response(&mut client_lines).await;
        assert_eq!(shutdown_resp.id, json!(3));

        server.await.expect("join server").expect("server ok");

        let err = external_sender
            .send("task/finished", Some(json!({ "task_id": "t1" })))
            .expect_err("send after writer shutdown should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_closes_writer_on_read_error_with_held_sender() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let (sender_tx, sender_rx) = tokio::sync::oneshot::channel();
        let mut sender_tx = Some(sender_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, _cancel, notifications| {
                let id = req.id.expect("request should have id");
                if let Some(tx) = sender_tx.take() {
                    _ = tx.send(notifications.clone());
                }
                ConcurrentAction::Reply(Response::ok(id, json!({ "ok": true })))
            },
        ));

        write_message(&mut client_write, &Request::new(1, "ping", json!({})))
            .await
            .expect("write ping");
        let resp = read_response(&mut client_lines).await;
        assert_eq!(resp.id, json!(1));

        let held_sender = sender_rx.await.expect("receive cloned NotificationSender");

        // Invalid UTF-8 triggers io::ErrorKind::InvalidData from read_line.
        client_write
            .write_all(b"\xFF\xFE\n")
            .await
            .expect("write invalid utf-8");

        let read_err = server
            .await
            .expect("join server")
            .expect_err("invalid utf-8 should return read error");
        assert_eq!(read_err.kind(), std::io::ErrorKind::InvalidData);

        let send_err = held_sender
            .send("task/output", Some(json!({ "task_id": "t1" })))
            .expect_err("writer task should be closed after read error");
        assert_eq!(send_err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_duplicate_in_flight_id_preserves_newer_cancellation() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let mut release_first_rx = Some(release_first_rx);
        let (second_started_tx, second_started_rx) = tokio::sync::oneshot::channel::<()>();
        let mut second_started_tx = Some(second_started_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, cancel, _notifications| {
                let id = req.id.expect("request should have id");
                match req.method.as_str() {
                    "first" => {
                        let rx = release_first_rx.take().expect("first called once");
                        ConcurrentAction::Spawn(Box::pin(async move {
                            _ = rx.await;
                            Response::ok(id, json!({ "which": "first" }))
                        }))
                    }
                    "second" => {
                        let started = second_started_tx.take().expect("second called once");
                        ConcurrentAction::Spawn(Box::pin(async move {
                            _ = started.send(());
                            cancel.cancelled().await;
                            Response::err(id, RpcError::request_cancelled("second cancelled"))
                        }))
                    }
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        write_message(&mut client_write, &Request::new(7, "first", json!({})))
            .await
            .expect("write first");
        write_message(&mut client_write, &Request::new(7, "second", json!({})))
            .await
            .expect("write second");
        second_started_rx.await.expect("second task started");

        // The first request's guard must preserve the second request's cancel token.
        _ = release_first_tx.send(());
        let first_resp = read_response(&mut client_lines).await;
        assert_eq!(first_resp.id, json!(7));
        assert_eq!(first_resp.result, Some(json!({ "which": "first" })));

        write_message(
            &mut client_write,
            &Notification::new(CANCEL_REQUEST_METHOD, json!({ "id": 7 })),
        )
        .await
        .expect("write cancel");
        let second_resp = read_response(&mut client_lines).await;
        assert_eq!(second_resp.id, json!(7));
        assert_eq!(
            second_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        write_message(&mut client_write, &Request::new(8, "shutdown", json!({})))
            .await
            .expect("write shutdown");
        let shutdown_resp = read_response(&mut client_lines).await;
        assert_eq!(shutdown_resp.id, json!(8));

        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_shutdown_async_flushes_cleanup_notifications_and_response() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            |req, cancel, notifications| {
                let id = req.id.expect("request should have id");
                match req.method.as_str() {
                    "slow" => ConcurrentAction::Spawn(Box::pin(async move {
                        cancel.cancelled().await;
                        Response::err(id, RpcError::request_cancelled("drained"))
                    })),
                    "shutdown" => {
                        let notes = notifications.clone();
                        ConcurrentAction::ShutdownAsync(Box::pin(async move {
                            notes
                                .send("server/closing", Some(json!({ "clean": true })))
                                .expect("writer remains open during ShutdownAsync");
                            Response::ok(id, json!({ "shutdown": "async" }))
                        }))
                    }
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        write_message(&mut client_write, &Request::new(1, "slow", json!({})))
            .await
            .expect("write slow");
        write_message(&mut client_write, &Request::new(2, "shutdown", json!({})))
            .await
            .expect("write shutdown");

        let slow_resp = read_response(&mut client_lines).await;
        assert_eq!(slow_resp.id, json!(1));
        assert_eq!(
            slow_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        let note_line = read_line(&mut client_lines)
            .await
            .expect("read notification")
            .expect("notification line");
        let note: Notification = serde_json::from_str(&note_line).expect("parse notification");
        assert_eq!(note.method, "server/closing");
        assert_eq!(note.params, Some(json!({ "clean": true })));

        let shutdown_resp = read_response(&mut client_lines).await;
        assert_eq!(shutdown_resp.id, json!(2));
        assert_eq!(shutdown_resp.result, Some(json!({ "shutdown": "async" })));

        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_aborts_stragglers_after_drain_timeout() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let mut started_tx = Some(started_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_millis(30),
            move |req, _cancel, _notifications| {
                let id = req.id.expect("request should have id");
                match req.method.as_str() {
                    "hung" => {
                        let started = started_tx.take().expect("hung called once");
                        ConcurrentAction::Spawn(Box::pin(async move {
                            _ = started.send(());
                            std::future::pending::<Response>().await
                        }))
                    }
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        write_message(&mut client_write, &Request::new(1, "hung", json!({})))
            .await
            .expect("write hung");
        started_rx.await.expect("hung task started");

        write_message(&mut client_write, &Request::new(2, "shutdown", json!({})))
            .await
            .expect("write shutdown");

        let shutdown_resp =
            tokio::time::timeout(Duration::from_secs(1), read_response(&mut client_lines))
                .await
                .expect("shutdown should abort straggler after drain_timeout");
        assert_eq!(shutdown_resp.id, json!(2));
        assert_eq!(shutdown_resp.result, Some(json!({})));

        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_cancels_superseded_duplicate_and_non_keyed_ids_on_shutdown() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut client_lines = BufReader::new(client_read);

        let cancelled_count = Arc::new(AtomicUsize::new(0));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let server_cancelled = Arc::clone(&cancelled_count);
        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(5),
            move |req, cancel, _notifications| {
                let id = req.id.expect("request should have id");
                match req.method.as_str() {
                    "slow" => {
                        let started = started_tx.clone();
                        let count = Arc::clone(&server_cancelled);
                        ConcurrentAction::Spawn(Box::pin(async move {
                            _ = started.send(());
                            cancel.cancelled().await;
                            count.fetch_add(1, Ordering::AcqRel);
                            Response::err(id, RpcError::request_cancelled("shutdown"))
                        }))
                    }
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        // Duplicate keyed ID (7) plus a non-keyed ID (null).
        write_message(&mut client_write, &Request::new(7, "slow", json!({})))
            .await
            .expect("write first duplicate");
        write_message(&mut client_write, &Request::new(7, "slow", json!({})))
            .await
            .expect("write second duplicate");
        write_message(
            &mut client_write,
            &Request::new(Value::Null, "slow", json!({})),
        )
        .await
        .expect("write non-keyed");

        for _ in 0..3 {
            started_rx.recv().await.expect("slow task started");
        }

        write_message(&mut client_write, &Request::new(9, "shutdown", json!({})))
            .await
            .expect("write shutdown");

        // All 3 tasks must be cancelled gracefully well before the 5s drain timeout.
        let responses = tokio::time::timeout(Duration::from_secs(1), async {
            let mut out = Vec::new();
            for _ in 0..4 {
                out.push(read_response(&mut client_lines).await);
            }
            out
        })
        .await
        .expect("shutdown should cancel superseded duplicate and non-keyed tasks");

        assert_eq!(cancelled_count.load(Ordering::Acquire), 3);
        let cancelled_responses = responses
            .iter()
            .filter(|r| r.error.as_ref().map(|e| e.code) == Some(REQUEST_CANCELLED))
            .count();
        assert_eq!(cancelled_responses, 3);
        assert!(responses.iter().any(|r| r.id == json!(9)));

        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_exits_when_writer_closes() {
        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);

        // Close the peer read half before the server writes its first reply.
        drop(client_read);

        let handled = Arc::new(AtomicUsize::new(0));
        let server_handled = Arc::clone(&handled);
        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, _cancel, _notifications| {
                server_handled.fetch_add(1, Ordering::AcqRel);
                let id = req.id.expect("request should have id");
                ConcurrentAction::Reply(Response::ok(id, json!({ "ok": true })))
            },
        ));

        // First request triggers a write to the closed peer read half, closing the writer task.
        write_message(&mut client_write, &Request::new(1, "ping", json!({})))
            .await
            .expect("write first request");

        // Keep client_write open: the server must still exit promptly because writer_tx closed.
        let res = tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server should exit without waiting for reader EOF")
            .expect("join server");
        assert!(res.is_err(), "server should return writer error");
        assert_eq!(handled.load(Ordering::Acquire), 1);
        drop(client_write);
    }

    #[tokio::test]
    async fn serve_ndjson_bidirectional_multiplexes_and_cancels_callbacks() {
        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);
        let mut client_lines = BufReader::new(client_read);
        let server = spawn_echo_callback_server(server_read, server_write);

        write_message(
            &mut client_write,
            &Request::new(1, "invoke", json!({ "tag": "first" })),
        )
        .await
        .expect("write first invoke");
        write_message(
            &mut client_write,
            &Request::new(2, "invoke", json!({ "tag": "second" })),
        )
        .await
        .expect("write second invoke");

        let cb1 = read_request(&mut client_lines).await;
        let cb2 = read_request(&mut client_lines).await;
        let (first_cb_id, second_cb_id) =
            if cb1.params.as_ref().and_then(|p| p.get("tag")) == Some(&json!("first")) {
                (cb1.id.expect("cb1 id"), cb2.id.expect("cb2 id"))
            } else {
                (cb2.id.expect("cb2 id"), cb1.id.expect("cb1 id"))
            };
        assert_ne!(first_cb_id, second_cb_id);

        write_message(
            &mut client_write,
            &Response::ok(second_cb_id, json!({ "which": "second" })),
        )
        .await
        .expect("write second callback response");

        let resp2 = tokio::time::timeout(Duration::from_secs(1), read_response(&mut client_lines))
            .await
            .expect("second response should not wait for first");
        assert_eq!(resp2.id, json!(2));
        assert_eq!(resp2.result, Some(json!({ "which": "second" })));

        write_message(&mut client_write, &Notification::cancel_request(1))
            .await
            .expect("write cancel for request 1");

        let mut saw_cancel_notice = false;
        let mut saw_cancel_resp = false;
        for _ in 0..2 {
            let line = tokio::time::timeout(Duration::from_secs(1), read_line(&mut client_lines))
                .await
                .expect("read frame after cancel")
                .expect("io ok")
                .expect("line present");
            let val: Value = serde_json::from_str(&line).expect("parse json");
            if val.get("method").and_then(Value::as_str) == Some(CANCEL_REQUEST_METHOD) {
                assert_eq!(
                    val.get("params").and_then(|p| p.get("id")),
                    Some(&first_cb_id)
                );
                saw_cancel_notice = true;
            } else {
                let resp: Response = serde_json::from_value(val).expect("parse response");
                assert_eq!(resp.id, json!(1));
                assert_eq!(resp.error.as_ref().map(|e| e.code), Some(REQUEST_CANCELLED));
                saw_cancel_resp = true;
            }
        }
        assert!(saw_cancel_notice, "expected $/cancelRequest for callback");
        assert!(saw_cancel_resp, "expected -32800 response for request 1");

        write_message(&mut client_write, &Request::new(3, "shutdown", json!({})))
            .await
            .expect("write shutdown");
        let shutdown_resp = read_response(&mut client_lines).await;
        assert_eq!(shutdown_resp.id, json!(3));
        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_bidirectional_wakes_pending_callbacks_on_eof() {
        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);
        let mut client_lines = BufReader::new(client_read);
        let server = tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(2),
            "cb",
            |req, _cancel, peer| {
                let id = req.id.expect("request should have id");
                let peer = peer.clone();
                // Call without a cancellation token so EOF must wake the caller via
                // pending_callbacks.clear() rather than shutdown_token cancellation.
                ConcurrentAction::Spawn(Box::pin(async move {
                    match peer
                        .call::<_, Value>("host/complete", &json!({ "tag": "eof" }), None)
                        .await
                    {
                        Ok(reply) => Response::ok(id, reply),
                        Err(err) => Response::err(id, err),
                    }
                }))
            },
        ));

        write_message(
            &mut client_write,
            &Request::new(1, "invoke", json!({ "tag": "eof" })),
        )
        .await
        .expect("write invoke");
        let cb = read_request(&mut client_lines).await;
        assert_eq!(cb.method, "host/complete");

        drop(client_write);
        tokio::time::timeout(Duration::from_millis(500), server)
            .await
            .expect("server should wake pending callback and exit promptly on EOF")
            .expect("join server")
            .expect("server ok");
    }

    #[tokio::test]
    async fn send_serialize_and_peer_handle_serialize_notifications_and_reject_bad_values() {
        struct FailingSerialize;

        impl serde::Serialize for FailingSerialize {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("unserializable"))
            }
        }

        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);
        let mut client_lines = BufReader::new(client_read);

        let server = tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(1),
            "cb",
            |req, _cancel, peer| {
                let id = req.id.expect("request id");
                match req.method.as_str() {
                    "emit" => {
                        peer.send_notification_serialize("note/peer", &json!({ "ok": true }))
                            .expect("peer send_notification_serialize");
                        peer.notifications()
                            .send_serialize("note/sender", &json!({ "n": 2 }))
                            .expect("sender send_serialize");
                        let err = peer
                            .send_notification_serialize("note/fail", &FailingSerialize)
                            .expect_err("failing serialize must error");
                        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
                        ConcurrentAction::Reply(Response::ok(id, json!({ "done": true })))
                    }
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        write_message(&mut client_write, &Request::new(1, "emit", json!({})))
            .await
            .expect("write emit");

        let mut notes = Vec::new();
        for _ in 0..2 {
            let line = read_line(&mut client_lines)
                .await
                .expect("read note")
                .expect("note line");
            notes.push(serde_json::from_str::<Notification>(&line).expect("parse note"));
        }
        assert_eq!(notes[0].method, "note/peer");
        assert_eq!(notes[0].params, Some(json!({ "ok": true })));
        assert_eq!(notes[1].method, "note/sender");
        assert_eq!(notes[1].params, Some(json!({ "n": 2 })));

        let resp = read_response(&mut client_lines).await;
        assert_eq!(resp.id, json!(1));

        write_message(&mut client_write, &Request::new(2, "shutdown", json!({})))
            .await
            .expect("write shutdown");
        let shutdown_resp = read_response(&mut client_lines).await;
        assert_eq!(shutdown_resp.id, json!(2));
        server.await.expect("join server").expect("server ok");
    }

    fn spawn_echo_callback_server(
        server_read: tokio::io::DuplexStream,
        server_write: tokio::io::DuplexStream,
    ) -> tokio::task::JoinHandle<std::io::Result<()>> {
        tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(2),
            "cb",
            |req, cancel, peer| {
                let id = req.id.expect("request should have id");
                let peer = peer.clone();
                match req.method.as_str() {
                    "invoke" => ConcurrentAction::Spawn(Box::pin(async move {
                        let tag = req
                            .params
                            .as_ref()
                            .and_then(|p| p.get("tag"))
                            .and_then(Value::as_str)
                            .unwrap_or("default")
                            .to_owned();
                        match peer
                            .call::<_, Value>(
                                "host/complete",
                                &json!({ "tag": tag }),
                                Some(&cancel),
                            )
                            .await
                        {
                            Ok(reply) => Response::ok(id, reply),
                            Err(err) => Response::err(id, err),
                        }
                    })),
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ))
    }

    async fn read_request<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Request {
        let line = read_line(reader).await.expect("read").expect("line");
        serde_json::from_str(&line).expect("parse request")
    }

    async fn read_response<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Response {
        let line = read_line(reader).await.expect("read").expect("line");
        serde_json::from_str(&line).expect("parse response")
    }

    #[test]
    fn in_flight_requests_tracks_ids_handles_invalid_inputs_and_guards_generations() {
        let in_flight = InFlightRequests::new();

        // Non-integer/non-string IDs are ignored by track and cancel_id.
        for unsupported in [Value::Null, json!(true), json!(1.5), json!({}), json!([])] {
            assert!(
                in_flight
                    .track(&unsupported, tokio_util::sync::CancellationToken::new())
                    .is_none(),
                "unsupported id {unsupported} should not be tracked"
            );
            assert!(!in_flight.cancel_id(&unsupported));
        }

        // Unknown IDs and malformed cancel params return false.
        assert!(!in_flight.cancel_id(&json!(99)));
        assert!(!in_flight.cancel_from_params(json!({ "wrong": 99 })));
        assert!(!in_flight.cancel_from_params(Value::Null));

        // Negative i64 IDs are tracked and cancelled via cancel_from_params.
        let signed_token = tokio_util::sync::CancellationToken::new();
        let signed_guard = in_flight
            .track(&json!(-7), signed_token.clone())
            .expect("negative i64 id should be tracked");
        assert!(in_flight.cancel_from_params(json!({ "id": -7 })));
        assert!(signed_token.is_cancelled());
        drop(signed_guard);
        assert!(!in_flight.cancel_id(&json!(-7)));

        // Dropping an older guard does not evict a newer request that reused the same ID.
        let first_token = tokio_util::sync::CancellationToken::new();
        let second_token = tokio_util::sync::CancellationToken::new();
        let first_guard = in_flight
            .track(&json!("req-1"), first_token.clone())
            .expect("first string id");
        let second_guard = in_flight
            .track(&json!("req-1"), second_token.clone())
            .expect("reused string id");

        drop(first_guard);
        assert!(in_flight.cancel_id(&json!("req-1")));
        assert!(!first_token.is_cancelled());
        assert!(second_token.is_cancelled());

        drop(second_guard);
        assert!(!in_flight.cancel_id(&json!("req-1")));
    }
}
