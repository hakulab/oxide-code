//! Concurrent NDJSON stdio and Unix domain socket transport loops for [`McpBridge`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ox_jsonrpc::unix::{
    SocketGuard, bind_private_unix_listener, reject_socket_shutdown, serve_unix_socket,
};
use ox_jsonrpc::{ConcurrentAction, serve_ndjson_concurrent};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

use super::McpBridge;
use crate::config::McpConfig;
use crate::protocol::{HOST_METHOD_LOG, RpcError, RpcResponse};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Runs the concurrent NDJSON JSON-RPC 2.0 plugin loop on stdio and an optional Unix domain socket.
///
/// The socket file permissions are restricted to `0o600` after binding. Callers should place
/// `listen_path` inside a private directory with `0o700` permissions so other local users cannot
/// connect between `bind` and `chmod`.
pub async fn serve<R, W>(
    reader: R,
    writer: W,
    config: McpConfig,
    listen_path: Option<PathBuf>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_inner(reader, writer, config, listen_path, None).await
}

#[cfg(test)]
pub(super) async fn serve_with_ready<R, W>(
    reader: R,
    writer: W,
    config: McpConfig,
    listen_path: Option<PathBuf>,
    ready: Option<oneshot::Sender<()>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_inner(reader, writer, config, listen_path, ready).await
}

async fn serve_inner<R, W>(
    reader: R,
    writer: W,
    config: McpConfig,
    listen_path: Option<PathBuf>,
    ready: Option<oneshot::Sender<()>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    config
        .validate()
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let bridge = McpBridge::new(config);
    let shutdown_token = bridge.shutdown_token();
    let bridge = Arc::new(Mutex::new(bridge));
    let socket_server = match listen_path {
        Some(path) => Some(UnixSocketServer::start(
            &path,
            Arc::clone(&bridge),
            shutdown_token.clone(),
            ready,
        )?),
        None => None,
    };

    let stdio_result = serve_connection(
        reader,
        writer,
        Arc::clone(&bridge),
        shutdown_token.clone(),
        true,
    )
    .await;

    shutdown_token.cancel();
    if let Some(server) = socket_server {
        server.shutdown().await;
    }
    McpBridge::shutdown_shared(&bridge).await;

    stdio_result
}

async fn serve_connection<R, W>(
    reader: R,
    writer: W,
    bridge: Arc<Mutex<McpBridge>>,
    shutdown_token: CancellationToken,
    allow_shutdown: bool,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_ndjson_concurrent(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        move |req, cancel, notifications| match (allow_shutdown, req.method.as_str()) {
            (false, "shutdown") => ConcurrentAction::Reply(reject_socket_shutdown(
                req.id
                    .expect("serve_ndjson_concurrent filters notifications"),
            )),
            (false, "initialize") => ConcurrentAction::Reply(RpcResponse::err(
                req.id
                    .expect("serve_ndjson_concurrent filters notifications"),
                RpcError::invalid_request("initialize is not permitted on socket connections"),
            )),
            (true, "shutdown") => {
                shutdown_token.cancel();
                ConcurrentAction::Shutdown(RpcResponse::ok(
                    req.id
                        .expect("serve_ndjson_concurrent filters notifications"),
                    json!({}),
                ))
            }
            _ => {
                let req_bridge = Arc::clone(&bridge);
                let notifications = notifications.clone();
                ConcurrentAction::Spawn(Box::pin(async move {
                    let outcome = McpBridge::dispatch_request(&req_bridge, req, cancel).await;
                    if allow_shutdown {
                        for log in &outcome.logs {
                            _ = notifications.send_serialize(HOST_METHOD_LOG, log);
                        }
                    }
                    outcome.response
                }))
            }
        },
    )
    .await
}

struct UnixSocketServer {
    _guard: SocketGuard,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl UnixSocketServer {
    fn start(
        path: &Path,
        bridge: Arc<Mutex<McpBridge>>,
        shutdown_token: CancellationToken,
        ready: Option<oneshot::Sender<()>>,
    ) -> std::io::Result<Self> {
        let (listener, guard) = bind_private_unix_listener(path)?;
        if let Some(tx) = ready {
            _ = tx.send(());
        }

        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            _ = serve_unix_socket(listener, None, Some(task_shutdown), move |stream| {
                let conn_bridge = Arc::clone(&bridge);
                let conn_shutdown = shutdown_token.clone();
                async move {
                    let (read_half, write_half) = stream.into_split();
                    _ = serve_connection(read_half, write_half, conn_bridge, conn_shutdown, false)
                        .await;
                }
            })
            .await;
        });

        Ok(Self {
            _guard: guard,
            shutdown,
            task,
        })
    }

    async fn shutdown(self) {
        self.shutdown.cancel();
        _ = self.task.await;
    }
}
