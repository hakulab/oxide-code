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
    CANCEL_REQUEST_METHOD, CancelRequestParams, FrameParseResult, JSONRPC_VERSION, LineReader,
    Notification, ParsedFrame, Request, Response, RpcError, parse_frame_detailed, write_message,
};

/// JSON-RPC 2.0 request dispatched to a `serve_ndjson*` handler (notifications already filtered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingRequest {
    /// Request identifier (guaranteed present).
    pub id: Value,
    /// Method name.
    pub method: String,
    /// Request parameters (defaults to `Value::Null` when omitted on the wire).
    pub params: Value,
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
    F: AsyncFnMut(IncomingRequest) -> DispatchAction,
{
    let mut lines = LineReader::new(reader);

    while let Some(line) = lines.read_line().await? {
        let req = match parse_frame_detailed(&line) {
            FrameParseResult::Frame(ParsedFrame::Request(req)) => req,
            FrameParseResult::Frame(ParsedFrame::Response(_))
            | FrameParseResult::InvalidResponse(_) => continue,
            FrameParseResult::InvalidFrame(err_resp) => {
                write_message(&mut writer, &err_resp).await?;
                continue;
            }
        };

        let Some(id) = req.id else {
            continue;
        };
        let incoming = IncomingRequest {
            id,
            method: req.method,
            params: req.params.unwrap_or(Value::Null),
        };

        match handler(incoming).await {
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
        let notification = Notification {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.into(),
            params,
        };
        self.tx
            .send(OutboundFrame::Notification(notification))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "notification writer closed"))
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
        let value = serde_json::to_value(params)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        self.send(method, Some(value))
    }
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
    notifications: NotificationSender,
    pending: PendingCallbackMap,
    next_id: Arc<AtomicU64>,
    id_prefix: Arc<str>,
}

impl PeerHandle {
    /// Returns a [`NotificationSender`] sharing this handle's outbound writer stream.
    #[must_use]
    pub fn notifications(&self) -> NotificationSender {
        self.notifications.clone()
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
        self.notifications.send_serialize(method, params)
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
        let prefix = &self.id_prefix;
        let wire_id = format!("{prefix}-{seq}");
        let key = RequestKey::Str(wire_id.clone());
        let req_id = Value::String(wire_id);

        let (resp_tx, resp_rx) = oneshot::channel();
        _ = lock_unpoisoned(&self.pending).insert(key.clone(), resp_tx);
        let mut guard = PendingCallbackGuard {
            pending: Arc::clone(&self.pending),
            tx: self.notifications.tx.clone(),
            key,
            req_id: req_id.clone(),
            completed: false,
        };

        let req = Request::new(req_id, method, params_val);
        if self
            .notifications
            .tx
            .send(OutboundFrame::Request(req))
            .is_err()
        {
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
    F: FnMut(IncomingRequest, CancellationToken, &NotificationSender) -> ConcurrentAction,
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
    F: FnMut(IncomingRequest, CancellationToken, &PeerHandle) -> ConcurrentAction,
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
        IncomingRequest,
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
    let (pending_callbacks, peer_handle) = build_peer_handle(&notifications, callback_id_prefix);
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

        let req = match parse_frame_detailed(&line) {
            FrameParseResult::Frame(ParsedFrame::Request(req)) => req,
            FrameParseResult::Frame(ParsedFrame::Response(resp)) => {
                if let Some(pending) = &state.pending_callbacks {
                    route_callback_response(pending, resp);
                }
                continue;
            }
            FrameParseResult::InvalidResponse(_) => continue,
            FrameParseResult::InvalidFrame(err_resp) => {
                _ = state.writer_tx.send(OutboundFrame::Response(*err_resp));
                continue;
            }
        };

        let Some(id) = req.id else {
            if req.method == CANCEL_REQUEST_METHOD {
                _ = state
                    .in_flight
                    .cancel_from_params(req.params.unwrap_or(Value::Null));
            }
            continue;
        };

        let track_id = id.clone();
        let incoming = IncomingRequest {
            id,
            method: req.method,
            params: req.params.unwrap_or(Value::Null),
        };
        let cancel = state.shutdown_token.child_token();

        match handler(
            incoming,
            cancel.clone(),
            &notifications,
            peer_handle.as_ref(),
        ) {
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
                spawn_request_task(&mut state, track_id, cancel, fut);
            }

            ConcurrentAction::Ignore => {}
        }
    }

    drop(peer_handle);
    drop(notifications);
    finish_shutdown(state, pending_shutdown, read_err).await
}

fn build_peer_handle(
    notifications: &NotificationSender,
    callback_id_prefix: Option<Arc<str>>,
) -> (Option<PendingCallbackMap>, Option<PeerHandle>) {
    match callback_id_prefix {
        Some(id_prefix) => {
            let pending: PendingCallbackMap = Arc::new(StdMutex::new(HashMap::new()));
            let handle = PeerHandle {
                notifications: notifications.clone(),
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

fn spawn_request_task(
    state: &mut ServerLoopState,
    track_id: Value,
    cancel: CancellationToken,
    fut: Pin<Box<dyn Future<Output = Response> + Send>>,
) {
    let guard = state.in_flight.track(&track_id, cancel);
    let task_writer = state.writer_tx.clone();
    _ = state.tasks.spawn(async move {
        let mut panic_guard = SpawnPanicGuard {
            id: Some(track_id),
            tx: task_writer.clone(),
        };
        let response = fut.await;
        panic_guard.id = None;
        drop(guard);
        _ = task_writer.send(OutboundFrame::Response(response));
    });
}

struct SpawnPanicGuard {
    id: Option<Value>,
    tx: mpsc::UnboundedSender<OutboundFrame>,
}

impl Drop for SpawnPanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(id) = self.id.take()
        {
            _ = self.tx.send(OutboundFrame::Response(Response::err(
                id,
                RpcError::internal_error("request handler panicked"),
            )));
        }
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

fn lock_unpoisoned<T: ?Sized>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use indoc::indoc;
    use serde_json::{Value, json};
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
    use tokio_util::sync::CancellationToken;

    use super::{
        ConcurrentAction, DispatchAction, InFlightRequests, serve_ndjson,
        serve_ndjson_bidirectional, serve_ndjson_concurrent,
    };
    use crate::testing::DuplexRpcClient;
    use crate::{
        CANCEL_REQUEST_METHOD, INTERNAL_ERROR, Notification, PARSE_ERROR, REQUEST_CANCELLED,
        Request, Response, RpcError, write_message,
    };

    #[tokio::test]
    async fn serve_ndjson_exits_cleanly_on_eof() {
        let input = indoc! {r#"
            {"jsonrpc":"2.0","id":1,"method":"ping"}
        "#};
        let mut output = Vec::new();

        serve_ndjson(input.as_bytes(), &mut output, async |req| {
            assert_eq!(req.params, Value::Null);
            DispatchAction::Reply(Response::ok(req.id, json!({ "pong": true })))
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
            {"jsonrpc":"2.0","result":{"missing_id":true}}
            {"jsonrpc":"2.0","method":"notify","params":{}}
            {"jsonrpc":"2.0","id":1,"method":"ignore","params":{}}
            {"jsonrpc":"2.0","id":2,"method":"echo","params":{"x":42}}
            {"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}
            {"jsonrpc":"2.0","id":4,"method":"echo","params":{"x":99}}
        "#};
        let mut output = Vec::new();
        let mut seen_methods = Vec::new();

        serve_ndjson(input.as_bytes(), &mut output, async |req| {
            seen_methods.push(req.method.clone());
            match req.method.as_str() {
                "ignore" => DispatchAction::Ignore,
                "echo" => DispatchAction::Reply(Response::ok(req.id, req.params)),
                "shutdown" => DispatchAction::Shutdown(Response::ok(req.id, json!({}))),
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

    #[test]
    fn in_flight_requests_tracks_ids_handles_invalid_inputs_and_guards_generations() {
        let in_flight = InFlightRequests::new();

        for unsupported in [Value::Null, json!(true), json!(1.5), json!({}), json!([])] {
            assert!(
                in_flight
                    .track(&unsupported, CancellationToken::new())
                    .is_none(),
                "unsupported id {unsupported} should not be tracked"
            );
            assert!(!in_flight.cancel_id(&unsupported));
        }

        assert!(!in_flight.cancel_id(&json!(99)));
        assert!(!in_flight.cancel_from_params(json!({ "wrong": 99 })));
        assert!(!in_flight.cancel_from_params(Value::Null));

        let signed_token = CancellationToken::new();
        let signed_guard = in_flight
            .track(&json!(-7), signed_token.clone())
            .expect("negative i64 id should be tracked");
        assert!(in_flight.cancel_from_params(json!({ "id": -7 })));
        assert!(signed_token.is_cancelled());
        drop(signed_guard);
        assert!(!in_flight.cancel_id(&json!(-7)));

        let first_token = CancellationToken::new();
        let second_token = CancellationToken::new();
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

    #[tokio::test]
    async fn serve_ndjson_concurrent_dispatches_concurrently_cancels_and_drains_on_shutdown() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            |req, cancel, _notifications| match req.method.as_str() {
                "slow" => ConcurrentAction::Spawn(Box::pin(async move {
                    cancel.cancelled().await;
                    Response::err(req.id, RpcError::request_cancelled("cancelled"))
                })),
                "fast" => {
                    assert_eq!(req.params, Value::Null);
                    ConcurrentAction::Reply(Response::ok(req.id, json!({ "fast": true })))
                }
                "ignore" => ConcurrentAction::Ignore,
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        client
            .write_raw(b"not-json\n")
            .await
            .expect("write invalid json");
        let parse_err = client.read_response().await.expect("read parse error");
        assert_eq!(parse_err.error.as_ref().map(|e| e.code), Some(PARSE_ERROR));

        client
            .write_frame(&Response::ok("stray-cb", json!({ "ignored": true })))
            .await
            .expect("write stray response");
        client
            .write_frame(&json!({ "jsonrpc": "2.0", "result": { "missing_id": true } }))
            .await
            .expect("write malformed response");

        client
            .send_request_with_id(json!("slow-1"), "slow", json!({}))
            .await
            .expect("write slow");
        client
            .send_request_with_id(json!("ignored-1"), "ignore", json!({}))
            .await
            .expect("write ignore");
        client
            .write_frame(&json!({ "jsonrpc": "2.0", "id": 2, "method": "fast" }))
            .await
            .expect("write fast without params");

        let fast_resp = client.read_response().await.expect("read fast response");
        assert_eq!(fast_resp.id, json!(2));
        assert_eq!(fast_resp.result, Some(json!({ "fast": true })));

        client.send_cancel("slow-1").await.expect("write cancel");

        let cancel_resp = client.read_response().await.expect("read cancel response");
        assert_eq!(cancel_resp.id, json!("slow-1"));
        assert_eq!(
            cancel_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        client
            .send_request_with_id(json!(3), "slow", json!({}))
            .await
            .expect("write second slow");
        client
            .send_request_with_id(json!(4), "shutdown", json!({}))
            .await
            .expect("write shutdown");

        let first_shutdown_line = client.read_response().await.expect("read drained slow");
        let second_shutdown_line = client.read_response().await.expect("read shutdown reply");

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
    async fn serve_ndjson_concurrent_spawn_panic_returns_internal_error_and_keeps_serving() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            |req, _cancel, _notifications| match req.method.as_str() {
                "boom" => ConcurrentAction::Spawn(Box::pin(async move {
                    panic!("simulated handler panic");
                })),
                "ping" => ConcurrentAction::Reply(Response::ok(req.id, json!({ "pong": true }))),
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        let boom_resp = client.call("boom", json!({})).await.expect("call boom");
        let err = boom_resp.error.expect("panic should return error response");
        assert_eq!(err.code, INTERNAL_ERROR);
        assert_eq!(err.message, "request handler panicked");

        let ping_resp = client.call("ping", json!({})).await.expect("call ping");
        assert_eq!(ping_resp.result, Some(json!({ "pong": true })));

        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_interleaves_notifications_and_closes_cleanly() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let (sender_tx, sender_rx) = tokio::sync::oneshot::channel();
        let mut sender_tx = Some(sender_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, _cancel, notifications| match req.method.as_str() {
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
                        Response::ok(req.id, json!({ "started": true }))
                    }))
                }
                "echo" => ConcurrentAction::Reply(Response::ok(req.id, json!({ "ok": true }))),
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        let start_id = client
            .send_request("start", json!({}))
            .await
            .expect("write start");
        let echo_id = client
            .send_request("echo", json!({}))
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
            let value = client.read_frame().await.expect("read frame");
            if value.get("id").is_some() {
                responses.push(serde_json::from_value::<Response>(value).expect("parse response"));
            } else {
                notifications
                    .push(serde_json::from_value::<Notification>(value).expect("parse note"));
            }
        }

        assert_eq!(responses.len(), 2);
        assert!(responses.iter().any(|r| r.id == start_id));
        assert!(responses.iter().any(|r| r.id == echo_id));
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
        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));

        let err = external_sender
            .send("task/finished", Some(json!({ "task_id": "t1" })))
            .expect_err("send after writer shutdown should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_closes_writer_on_read_error_with_held_sender() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let (sender_tx, sender_rx) = tokio::sync::oneshot::channel();
        let mut sender_tx = Some(sender_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, _cancel, notifications| {
                if let Some(tx) = sender_tx.take() {
                    _ = tx.send(notifications.clone());
                }
                ConcurrentAction::Reply(Response::ok(req.id, json!({ "ok": true })))
            },
        ));

        let resp = client.call("ping", json!({})).await.expect("call ping");
        assert_eq!(resp.id, json!(1));

        let held_sender = sender_rx.await.expect("receive cloned NotificationSender");

        // Invalid UTF-8 triggers io::ErrorKind::InvalidData from read_line.
        client
            .write_raw(b"\xFF\xFE\n")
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
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
        let mut release_first_rx = Some(release_first_rx);
        let (second_started_tx, second_started_rx) = tokio::sync::oneshot::channel::<()>();
        let mut second_started_tx = Some(second_started_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            move |req, cancel, _notifications| match req.method.as_str() {
                "first" => {
                    let rx = release_first_rx.take().expect("first called once");
                    ConcurrentAction::Spawn(Box::pin(async move {
                        _ = rx.await;
                        Response::ok(req.id, json!({ "which": "first" }))
                    }))
                }
                "second" => {
                    let started = second_started_tx.take().expect("second called once");
                    ConcurrentAction::Spawn(Box::pin(async move {
                        _ = started.send(());
                        cancel.cancelled().await;
                        Response::err(req.id, RpcError::request_cancelled("second cancelled"))
                    }))
                }
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        client
            .send_request_with_id(json!(7), "first", json!({}))
            .await
            .expect("write first");
        client
            .send_request_with_id(json!(7), "second", json!({}))
            .await
            .expect("write second");
        second_started_rx.await.expect("second task started");

        // The first request's guard must preserve the second request's cancel token.
        _ = release_first_tx.send(());
        let first_resp = client.read_response().await.expect("read first response");
        assert_eq!(first_resp.id, json!(7));
        assert_eq!(first_resp.result, Some(json!({ "which": "first" })));

        client.send_cancel(7).await.expect("write cancel");
        let second_resp = client.read_response().await.expect("read second response");
        assert_eq!(second_resp.id, json!(7));
        assert_eq!(
            second_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_shutdown_async_flushes_cleanup_notifications_and_response() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(1),
            |req, cancel, notifications| match req.method.as_str() {
                "slow" => ConcurrentAction::Spawn(Box::pin(async move {
                    cancel.cancelled().await;
                    Response::err(req.id, RpcError::request_cancelled("drained"))
                })),
                "shutdown" => {
                    let notes = notifications.clone();
                    ConcurrentAction::ShutdownAsync(Box::pin(async move {
                        notes
                            .send("server/closing", Some(json!({ "clean": true })))
                            .expect("writer remains open during ShutdownAsync");
                        Response::ok(req.id, json!({ "shutdown": "async" }))
                    }))
                }
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        let slow_id = client
            .send_request("slow", json!({}))
            .await
            .expect("write slow");
        let shutdown_id = client
            .send_request("shutdown", json!({}))
            .await
            .expect("write shutdown");

        let slow_resp = client.read_response().await.expect("read slow response");
        assert_eq!(slow_resp.id, slow_id);
        assert_eq!(
            slow_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        let note = client
            .read_notification()
            .await
            .expect("read shutdown notification");
        assert_eq!(note.method, "server/closing");
        assert_eq!(note.params, Some(json!({ "clean": true })));

        let shutdown_resp = client
            .read_response()
            .await
            .expect("read shutdown response");
        assert_eq!(shutdown_resp.id, shutdown_id);
        assert_eq!(shutdown_resp.result, Some(json!({ "shutdown": "async" })));

        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_aborts_stragglers_after_drain_timeout() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();
        client = client.with_timeout(Duration::from_secs(1));

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let mut started_tx = Some(started_tx);

        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_millis(30),
            move |req, _cancel, _notifications| match req.method.as_str() {
                "hung" => {
                    let started = started_tx.take().expect("hung called once");
                    ConcurrentAction::Spawn(Box::pin(async move {
                        _ = started.send(());
                        std::future::pending::<Response>().await
                    }))
                }
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        _ = client
            .send_request("hung", json!({}))
            .await
            .expect("write hung");
        started_rx.await.expect("hung task started");

        let shutdown_id = client
            .send_request("shutdown", json!({}))
            .await
            .expect("write shutdown");
        let shutdown_resp = client
            .read_response()
            .await
            .expect("shutdown should abort straggler after drain_timeout");
        assert_eq!(shutdown_resp.id, shutdown_id);
        assert_eq!(shutdown_resp.result, Some(json!({})));

        drop(client);
        server.await.expect("join server").expect("server ok");
    }

    #[tokio::test]
    async fn serve_ndjson_concurrent_cancels_superseded_duplicate_and_non_keyed_ids_on_shutdown() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();
        client = client.with_timeout(Duration::from_secs(1));

        let cancelled_count = Arc::new(AtomicUsize::new(0));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let server_cancelled = Arc::clone(&cancelled_count);
        let server = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_secs(5),
            move |req, cancel, _notifications| match req.method.as_str() {
                "slow" => {
                    let started = started_tx.clone();
                    let count = Arc::clone(&server_cancelled);
                    ConcurrentAction::Spawn(Box::pin(async move {
                        _ = started.send(());
                        cancel.cancelled().await;
                        count.fetch_add(1, Ordering::AcqRel);
                        Response::err(req.id, RpcError::request_cancelled("shutdown"))
                    }))
                }
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        // Duplicate keyed ID (7) plus a non-keyed ID (null).
        client
            .send_request_with_id(json!(7), "slow", json!({}))
            .await
            .expect("write first duplicate");
        client
            .send_request_with_id(json!(7), "slow", json!({}))
            .await
            .expect("write second duplicate");
        client
            .send_request_with_id(Value::Null, "slow", json!({}))
            .await
            .expect("write non-keyed");

        for _ in 0..3 {
            started_rx.recv().await.expect("slow task started");
        }

        client
            .send_request_with_id(json!(9), "shutdown", json!({}))
            .await
            .expect("write shutdown");

        // All 3 tasks must be cancelled gracefully well before the 5s drain timeout.
        let mut responses = Vec::new();
        for _ in 0..4 {
            responses.push(
                client
                    .read_response()
                    .await
                    .expect("shutdown should cancel superseded duplicate and non-keyed tasks"),
            );
        }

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
                ConcurrentAction::Reply(Response::ok(req.id, json!({ "ok": true })))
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
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();
        client = client.with_timeout(Duration::from_secs(1));
        let server = spawn_echo_callback_server(server_read, server_write);

        let first_id = client
            .send_request("invoke", json!({ "tag": "first" }))
            .await
            .expect("write first invoke");
        let second_id = client
            .send_request("invoke", json!({ "tag": "second" }))
            .await
            .expect("write second invoke");

        let cb1 = client.read_request().await.expect("read cb1");
        let cb2 = client.read_request().await.expect("read cb2");
        let (first_cb_id, second_cb_id) =
            if cb1.params.as_ref().and_then(|p| p.get("tag")) == Some(&json!("first")) {
                (cb1.id.expect("cb1 id"), cb2.id.expect("cb2 id"))
            } else {
                (cb2.id.expect("cb2 id"), cb1.id.expect("cb1 id"))
            };
        assert_ne!(first_cb_id, second_cb_id);

        client
            .write_frame(&Response::ok(second_cb_id, json!({ "which": "second" })))
            .await
            .expect("write second callback response");

        let resp2 = client
            .read_response()
            .await
            .expect("second response should not wait for first");
        assert_eq!(resp2.id, second_id);
        assert_eq!(resp2.result, Some(json!({ "which": "second" })));

        client
            .send_cancel(first_id.clone())
            .await
            .expect("write cancel for request 1");

        let mut saw_cancel_notice = false;
        let mut saw_cancel_resp = false;
        for _ in 0..2 {
            let val = client.read_frame().await.expect("read frame after cancel");
            if val.get("method").and_then(Value::as_str) == Some(CANCEL_REQUEST_METHOD) {
                assert_eq!(
                    val.get("params").and_then(|p| p.get("id")),
                    Some(&first_cb_id)
                );
                saw_cancel_notice = true;
            } else {
                let resp: Response = serde_json::from_value(val).expect("parse response");
                assert_eq!(resp.id, first_id);
                assert_eq!(resp.error.as_ref().map(|e| e.code), Some(REQUEST_CANCELLED));
                saw_cancel_resp = true;
            }
        }
        assert!(saw_cancel_notice, "expected $/cancelRequest for callback");
        assert!(saw_cancel_resp, "expected -32800 response for request 1");

        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));
    }

    #[tokio::test]
    async fn serve_ndjson_bidirectional_wakes_pending_callbacks_on_eof() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();
        let (err_tx, err_rx) = tokio::sync::oneshot::channel();
        let mut err_tx = Some(err_tx);

        let server = tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(2),
            "cb",
            move |req, _cancel, peer| {
                let peer = peer.clone();
                let err_tx = err_tx.take();
                // Call without a cancellation token so EOF must wake the caller via
                // pending_callbacks.clear() rather than shutdown_token cancellation.
                ConcurrentAction::Spawn(Box::pin(async move {
                    match peer
                        .call::<_, Value>("host/complete", &json!({ "tag": "eof" }), None)
                        .await
                    {
                        Ok(reply) => Response::ok(req.id, reply),
                        Err(err) => {
                            if let Some(tx) = err_tx {
                                _ = tx.send(err.clone());
                            }
                            Response::err(req.id, err)
                        }
                    }
                }))
            },
        ));

        _ = client
            .send_request("invoke", json!({ "tag": "eof" }))
            .await
            .expect("write invoke");
        let cb = client.read_request().await.expect("read callback request");
        assert_eq!(cb.method, "host/complete");

        client.close_writer().await.expect("close client writer");
        tokio::time::timeout(Duration::from_millis(500), server)
            .await
            .expect("server should wake pending callback and exit promptly on EOF")
            .expect("join server")
            .expect("server ok");

        let err = err_rx.await.expect("callback should report EOF error");
        assert_eq!(err.code, INTERNAL_ERROR);
        let msg = &err.message;
        assert!(
            msg.contains("peer closed connection"),
            "unexpected EOF error message: {msg}"
        );
    }

    #[tokio::test]
    async fn peer_handle_call_propagates_rpc_error_and_deserialization_failure() {
        #[derive(serde::Deserialize)]
        struct ExpectedPayload {
            #[expect(dead_code, reason = "only deserialization failure is exercised")]
            count: u64,
        }

        let (mut client, server_read, server_write) = DuplexRpcClient::pair();
        client = client.with_timeout(Duration::from_secs(1));

        let server = tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(1),
            "cb",
            |req, _cancel, peer| {
                let peer = peer.clone();
                match req.method.as_str() {
                    "rpc_error" => ConcurrentAction::Spawn(Box::pin(async move {
                        match peer.call::<_, Value>("host/fail", &json!({}), None).await {
                            Ok(val) => Response::ok(req.id, val),
                            Err(err) => Response::err(req.id, err),
                        }
                    })),
                    "bad_payload" => ConcurrentAction::Spawn(Box::pin(async move {
                        match peer
                            .call::<_, ExpectedPayload>("host/wrong_type", &json!({}), None)
                            .await
                        {
                            Ok(_) => Response::ok(req.id, json!({})),
                            Err(err) => Response::err(req.id, err),
                        }
                    })),
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        req.id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        let err_id = client
            .send_request("rpc_error", json!({}))
            .await
            .expect("write rpc_error");
        let cb_err = client.read_request().await.expect("read host/fail");
        assert_eq!(cb_err.method, "host/fail");
        client
            .write_frame(&Response::err(
                cb_err.id.expect("cb_err id"),
                RpcError::invalid_params("bad arg"),
            ))
            .await
            .expect("write host/fail error");
        let rpc_err_resp = client.read_response().await.expect("read rpc_error reply");
        assert_eq!(rpc_err_resp.id, err_id);
        assert_eq!(
            rpc_err_resp.error,
            Some(RpcError::invalid_params("bad arg"))
        );

        let bad_id = client
            .send_request("bad_payload", json!({}))
            .await
            .expect("write bad_payload");
        let cb_bad = client.read_request().await.expect("read host/wrong_type");
        client
            .write_frame(&Response::ok(
                cb_bad.id.expect("cb_bad id"),
                json!({ "count": "not-a-number" }),
            ))
            .await
            .expect("write wrong_type payload");
        let bad_resp = client
            .read_response()
            .await
            .expect("read bad_payload reply");
        assert_eq!(bad_resp.id, bad_id);
        let bad_err = bad_resp.error.expect("deserialization should fail");
        assert_eq!(bad_err.code, INTERNAL_ERROR);
        assert!(
            bad_err
                .message
                .contains("invalid `host/wrong_type` result payload")
        );

        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));
    }

    #[tokio::test]
    async fn peer_handle_call_handles_pre_cancel_and_mid_flight_drop() {
        let (mut client, server_read, server_write) = DuplexRpcClient::pair();
        client = client.with_timeout(Duration::from_secs(1));

        let server = tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(1),
            "cb",
            |req, _cancel, peer| {
                let peer = peer.clone();
                match req.method.as_str() {
                    "pre_cancelled" => ConcurrentAction::Spawn(Box::pin(async move {
                        let token = CancellationToken::new();
                        token.cancel();
                        match peer
                            .call::<_, Value>("host/never_sent", &json!({}), Some(&token))
                            .await
                        {
                            Ok(val) => Response::ok(req.id, val),
                            Err(err) => Response::err(req.id, err),
                        }
                    })),
                    "drop_mid_flight" => ConcurrentAction::Spawn(Box::pin(async move {
                        let params = json!({});
                        let call_fut = peer.call::<_, Value>("host/slow", &params, None);
                        tokio::pin!(call_fut);
                        tokio::select! {
                            biased;
                            res = &mut call_fut => panic!("unexpected completion: {res:?}"),
                            () = tokio::time::sleep(Duration::from_millis(20)) => {}
                        }
                        Response::ok(req.id, json!({ "dropped": true }))
                    })),
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        req.id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ));

        let pre_id = client
            .send_request("pre_cancelled", json!({}))
            .await
            .expect("write pre_cancelled");
        let pre_resp = client
            .read_response()
            .await
            .expect("read pre_cancelled response");
        assert_eq!(pre_resp.id, pre_id);
        assert_eq!(
            pre_resp.error.as_ref().map(|e| e.code),
            Some(REQUEST_CANCELLED)
        );

        let drop_id = client
            .send_request("drop_mid_flight", json!({}))
            .await
            .expect("write drop_mid_flight");
        let cb_slow = client.read_request().await.expect("read host/slow");
        let slow_cb_id = cb_slow.id.expect("cb_slow id");
        let mut saw_cancel = false;
        let mut saw_drop_resp = false;
        for _ in 0..2 {
            let frame = client.read_frame().await.expect("read drop frame");
            if frame.get("method").and_then(Value::as_str) == Some(CANCEL_REQUEST_METHOD) {
                assert_eq!(
                    frame.get("params").and_then(|p| p.get("id")),
                    Some(&slow_cb_id)
                );
                saw_cancel = true;
            } else {
                let resp: Response = serde_json::from_value(frame).expect("parse drop response");
                assert_eq!(resp.id, drop_id);
                assert_eq!(resp.result, Some(json!({ "dropped": true })));
                saw_drop_resp = true;
            }
        }
        assert!(saw_cancel, "expected $/cancelRequest on mid-flight drop");
        assert!(saw_drop_resp, "expected response for drop_mid_flight");

        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));
    }

    #[tokio::test]
    async fn send_serialize_and_peer_handle_serialize_notifications_and_reject_bad_values() {
        struct FailingSerialize;

        impl serde::Serialize for FailingSerialize {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("unserializable"))
            }
        }

        let (mut client, server_read, server_write) = DuplexRpcClient::pair();

        let server = tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(1),
            "cb",
            |req, _cancel, peer| match req.method.as_str() {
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
                    ConcurrentAction::Reply(Response::ok(req.id, json!({ "done": true })))
                }
                "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                other => ConcurrentAction::Reply(Response::err(
                    req.id,
                    RpcError::method_not_found(other),
                )),
            },
        ));

        let emit_id = client
            .send_request("emit", json!({}))
            .await
            .expect("write emit");

        let first_note = client.read_notification().await.expect("read first note");
        let second_note = client.read_notification().await.expect("read second note");
        assert_eq!(first_note.method, "note/peer");
        assert_eq!(first_note.params, Some(json!({ "ok": true })));
        assert_eq!(second_note.method, "note/sender");
        assert_eq!(second_note.params, Some(json!({ "n": 2 })));

        let resp = client.read_response().await.expect("read emit response");
        assert_eq!(resp.id, emit_id);

        let shutdown_resp = client.shutdown(server).await.expect("shutdown server");
        assert_eq!(shutdown_resp.result, Some(json!({})));
    }

    fn spawn_echo_callback_server(
        server_read: ReadHalf<DuplexStream>,
        server_write: WriteHalf<DuplexStream>,
    ) -> tokio::task::JoinHandle<std::io::Result<()>> {
        tokio::spawn(serve_ndjson_bidirectional(
            server_read,
            server_write,
            Duration::from_secs(2),
            "cb",
            |req, cancel, peer| {
                let peer = peer.clone();
                match req.method.as_str() {
                    "invoke" => ConcurrentAction::Spawn(Box::pin(async move {
                        let tag = req
                            .params
                            .get("tag")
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
                            Ok(reply) => Response::ok(req.id, reply),
                            Err(err) => Response::err(req.id, err),
                        }
                    })),
                    "shutdown" => ConcurrentAction::Shutdown(Response::ok(req.id, json!({}))),
                    other => ConcurrentAction::Reply(Response::err(
                        req.id,
                        RpcError::method_not_found(other),
                    )),
                }
            },
        ))
    }
}
