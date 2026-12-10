//! NDJSON stdio and Unix domain socket transport loops for [`McpBridge`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ox_jsonrpc::unix::{
    SocketGuard, bind_private_unix_listener, reject_socket_shutdown, verify_peer_uid,
};
use ox_jsonrpc::{DispatchAction, serve_ndjson};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, oneshot};

use super::McpBridge;
use crate::config::McpConfig;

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
    let bridge = Arc::new(Mutex::new(McpBridge::new(config)));
    let socket_server = match listen_path {
        Some(path) => Some(UnixSocketServer::start(&path, Arc::clone(&bridge), ready)?),
        None => None,
    };

    let stdio_result = serve_connection(reader, writer, Arc::clone(&bridge), true).await;

    if let Some(server) = socket_server {
        server.shutdown().await;
    }
    bridge.lock().await.shutdown().await;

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
    serve_ndjson(reader, writer, async move |_lines, _writer, req| {
        if !allow_shutdown && req.method == "shutdown" {
            let id = req.id.expect("serve_ndjson filters notifications");
            return DispatchAction::Reply(reject_socket_shutdown(id));
        }

        match bridge.lock().await.handle_request(req).await {
            (Some(resp), true) if allow_shutdown => DispatchAction::Shutdown(resp),
            (Some(resp), _) => DispatchAction::Reply(resp),
            (None, _) => DispatchAction::Ignore,
        }
    })
    .await
}

struct UnixSocketServer {
    _guard: SocketGuard,
    accept_task: tokio::task::JoinHandle<()>,
    tasks: Arc<Mutex<tokio::task::JoinSet<()>>>,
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

        let tasks = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
        let accept_tasks = Arc::clone(&tasks);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                if verify_peer_uid(&stream).is_err() {
                    drop(stream);
                    continue;
                }
                let conn_bridge = Arc::clone(&bridge);
                let mut tasks = accept_tasks.lock().await;
                while tasks.try_join_next().is_some() {}
                tasks.spawn(async move {
                    let (read_half, write_half) = stream.into_split();
                    _ = serve_connection(read_half, write_half, conn_bridge, false).await;
                });
            }
        });

        Ok(Self {
            _guard: guard,
            accept_task,
            tasks,
        })
    }

    async fn shutdown(self) {
        self.accept_task.abort();
        _ = self.accept_task.await;
        self.tasks.lock().await.shutdown().await;
    }
}
