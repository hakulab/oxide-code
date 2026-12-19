//! NDJSON stdio and Unix domain socket transport loops for [`McpBridge`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_jsonrpc::unix::{
    SocketGuard, bind_private_unix_listener, reject_socket_shutdown, serve_unix_socket,
};
use ox_jsonrpc::{DispatchAction, RpcError, serve_ndjson, write_message};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

use super::McpBridge;
use crate::config::McpConfig;
use crate::protocol::{HOST_METHOD_LOG, HostLogParams, RpcNotification, RpcResponse};

/// Runs the NDJSON JSON-RPC 2.0 plugin loop on stdio and an optional Unix domain socket.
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
    W: AsyncWrite + Unpin,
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
    W: AsyncWrite + Unpin,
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
    W: AsyncWrite + Unpin,
{
    config
        .validate()
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let bridge = Arc::new(Mutex::new(McpBridge::new(config)));
    let socket_server = match listen_path {
        Some(path) => Some(UnixSocketServer::start(&path, Arc::clone(&bridge), ready)?),
        None => None,
    };

    let stdio_result = serve_connection(reader, writer, Arc::clone(&bridge), true).await;

    McpBridge::begin_shutdown(&bridge).await;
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
    allow_shutdown: bool,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_ndjson(reader, writer, async move |_lines, writer, req| {
        if !allow_shutdown && req.method == "shutdown" {
            let id = req.id.expect("serve_ndjson filters notifications");
            return DispatchAction::Reply(reject_socket_shutdown(id));
        }
        if !allow_shutdown && req.method == "initialize" {
            let id = req.id.expect("serve_ndjson filters notifications");
            return DispatchAction::Reply(RpcResponse::err(
                id,
                RpcError::invalid_request("initialize is not permitted on socket connections"),
            ));
        }

        let outcome = McpBridge::dispatch_request(&bridge, req).await;
        if allow_shutdown {
            for log in &outcome.logs {
                emit_host_log(writer, log).await;
            }
        }
        match (outcome.response, outcome.shutdown) {
            (Some(resp), true) if allow_shutdown => DispatchAction::Shutdown(resp),
            (Some(resp), _) => DispatchAction::Reply(resp),
            (None, _) => DispatchAction::Ignore,
        }
    })
    .await
}

async fn emit_host_log<W>(writer: &mut W, params: &HostLogParams)
where
    W: AsyncWrite + Unpin,
{
    if let Ok(params_val) = serde_json::to_value(params) {
        let notification = RpcNotification::new(HOST_METHOD_LOG, params_val);
        _ = write_message(writer, &notification).await;
    }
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
                async move {
                    let (read_half, write_half) = stream.into_split();
                    _ = serve_connection(read_half, write_half, conn_bridge, false).await;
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
