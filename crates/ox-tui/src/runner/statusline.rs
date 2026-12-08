//! Background statusline refresher talking to `ox-plugin-statusline` or a custom command.

use std::env;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_core::plugin::resolve_plugin_binary;
use ox_jsonrpc::{Request, send_request};
use ratatui::text::Line;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::app::App;
use crate::render::statusline::{
    StatusLineInput, StatusLineOutput, parse_ansi_line_slice, parse_ansi_lines,
    run_statusline_command,
};

const PLUGIN_BINARY_BASE: &str = "ox-plugin-statusline";
const DAEMON_IDLE_TIMEOUT_SECS: &str = "30";
const SOCKET_CONNECT_ATTEMPTS: usize = 5;
const SOCKET_CONNECT_BACKOFF: Duration = Duration::from_millis(20);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
const RPC_RENDER_TIMEOUT: Duration = Duration::from_secs(5);

struct PluginWorkerRequest {
    input: StatusLineInput,
    reply_tx: mpsc::UnboundedSender<Vec<Line<'static>>>,
}

/// Manages asynchronous statusline rendering with dirty-key deduplication, single-in-flight
/// coalescing, and resize debouncing.
pub(super) struct StatuslineRefresher {
    result_tx: mpsc::UnboundedSender<Vec<Line<'static>>>,
    pub(super) result_rx: mpsc::UnboundedReceiver<Vec<Line<'static>>>,
    pub(super) in_flight: bool,
    last_sent: Option<StatusLineInput>,
    pending_input: Option<(Option<Vec<String>>, StatusLineInput)>,
    resize_debounce: Option<(Instant, Option<Vec<String>>, StatusLineInput)>,
    worker_tx: Option<mpsc::UnboundedSender<PluginWorkerRequest>>,
}

impl StatuslineRefresher {
    pub(super) fn new() -> Self {
        let (result_tx, result_rx) = mpsc::unbounded_channel();
        Self {
            result_tx,
            result_rx,
            in_flight: false,
            last_sent: None,
            pending_input: None,
            resize_debounce: None,
            worker_tx: None,
        }
    }

    pub(super) fn debounce_deadline(&self) -> Option<Instant> {
        self.resize_debounce.as_ref().map(|(at, _, _)| *at)
    }

    pub(super) fn poll_refresh(&mut self, app: &App, width: u16) {
        if !app.statusline().enabled {
            self.pending_input = None;
            self.resize_debounce = None;
            return;
        }

        let input = app.statusline_input(width);
        let command = app.statusline().command.clone();

        if self
            .pending_input
            .as_ref()
            .is_some_and(|(cmd, queued)| cmd == &command && queued == &input)
        {
            return;
        }
        if self.pending_input.is_none()
            && self
                .resize_debounce
                .as_ref()
                .is_some_and(|(_, cmd, queued)| cmd == &command && queued == &input)
        {
            return;
        }
        if self.pending_input.is_none()
            && self.resize_debounce.is_none()
            && self.last_sent.as_ref() == Some(&input)
        {
            return;
        }

        if let Some(prev) = self.last_sent.as_ref()
            && is_width_only_change(prev, &input)
        {
            self.pending_input = None;
            self.resize_debounce = Some((Instant::now() + RESIZE_DEBOUNCE, command, input));
            return;
        }

        self.resize_debounce = None;
        if self.in_flight {
            self.pending_input = Some((command, input));
            return;
        }

        self.dispatch(command, input);
    }

    pub(super) fn flush_resize_debounce(&mut self) {
        let Some((_, command, input)) = self.resize_debounce.take() else {
            return;
        };
        if self.in_flight {
            self.pending_input = Some((command, input));
            return;
        }
        self.dispatch(command, input);
    }

    pub(super) fn complete_in_flight(&mut self) {
        self.in_flight = false;
        if let Some((command, input)) = self.pending_input.take() {
            self.dispatch(command, input);
        }
    }

    fn dispatch(&mut self, command: Option<Vec<String>>, input: StatusLineInput) {
        self.last_sent = Some(input.clone());
        self.in_flight = true;

        if let Some(cmd) = command {
            let tx = self.result_tx.clone();
            tokio::task::spawn_blocking(move || {
                let lines = run_statusline_command(&cmd, &input)
                    .map(|raw| parse_ansi_lines(&raw))
                    .unwrap_or_default();
                _ = tx.send(lines);
            });
            return;
        }

        let worker_tx = self.worker_tx.get_or_insert_with(spawn_plugin_worker);
        let req = PluginWorkerRequest {
            input,
            reply_tx: self.result_tx.clone(),
        };
        if worker_tx.send(req).is_err() {
            let fresh = spawn_plugin_worker();
            let retry_req = PluginWorkerRequest {
                input: self.last_sent.clone().expect("last_sent was just stored"),
                reply_tx: self.result_tx.clone(),
            };
            _ = fresh.send(retry_req);
            self.worker_tx = Some(fresh);
        }
    }
}

fn is_width_only_change(prev: &StatusLineInput, next: &StatusLineInput) -> bool {
    prev.width != next.width
        && prev.cwd == next.cwd
        && prev.model == next.model
        && prev.context == next.context
        && prev.status == next.status
        && prev.expanded == next.expanded
        && prev.theme == next.theme
        && prev.glyphs == next.glyphs
        && prev.config == next.config
}

fn spawn_plugin_worker() -> mpsc::UnboundedSender<PluginWorkerRequest> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(plugin_worker_loop(rx));
    tx
}

enum PluginTransport {
    UnixSocket {
        reader: BufReader<OwnedReadHalf>,
        writer: OwnedWriteHalf,
    },
    StdioChild {
        _child: Box<Child>,
        reader: BufReader<ChildStdout>,
        writer: ChildStdin,
    },
}

impl PluginTransport {
    async fn render(&mut self, id: u64, input: &StatusLineInput) -> Result<StatusLineOutput> {
        match self {
            Self::UnixSocket { reader, writer } => rpc_render(reader, writer, id, input).await,
            Self::StdioChild { reader, writer, .. } => rpc_render(reader, writer, id, input).await,
        }
    }
}

async fn rpc_render<R, W>(
    reader: &mut R,
    writer: &mut W,
    id: u64,
    input: &StatusLineInput,
) -> Result<StatusLineOutput>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let params = serde_json::to_value(input).context("serialize statusline render params")?;
    let request = Request::new(id, "render", params);
    let response = send_request(reader, writer, &request)
        .await
        .context("send statusline render request")?;
    let result = response
        .into_result()
        .map_err(|err| anyhow::anyhow!("statusline render RPC error: {err:?}"))?;
    serde_json::from_value(result).context("deserialize statusline render output")
}

async fn plugin_worker_loop(mut rx: mpsc::UnboundedReceiver<PluginWorkerRequest>) {
    let mut transport: Option<PluginTransport> = None;
    let mut next_id: u64 = 1;
    let mut binary_missing = false;

    while let Some(req) = rx.recv().await {
        if binary_missing {
            _ = req.reply_tx.send(Vec::new());
            continue;
        }

        let lines = render_with_reconnect(
            &mut transport,
            &mut next_id,
            &mut binary_missing,
            &req.input,
        )
        .await;
        _ = req.reply_tx.send(lines);
    }
}

async fn render_with_reconnect(
    transport: &mut Option<PluginTransport>,
    next_id: &mut u64,
    binary_missing: &mut bool,
    input: &StatusLineInput,
) -> Vec<Line<'static>> {
    render_with_reconnect_using(
        transport,
        next_id,
        binary_missing,
        input,
        RPC_RENDER_TIMEOUT,
        || async {
            let mut missing = false;
            let conn = connect_transport(&mut missing).await;
            (conn, missing)
        },
    )
    .await
}

async fn render_with_reconnect_using<F, Fut>(
    transport: &mut Option<PluginTransport>,
    next_id: &mut u64,
    binary_missing: &mut bool,
    input: &StatusLineInput,
    timeout: Duration,
    mut connect: F,
) -> Vec<Line<'static>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = (Option<PluginTransport>, bool)>,
{
    if transport.is_none() {
        let (conn, missing) = connect().await;
        *binary_missing |= missing;
        *transport = conn;
        if transport.is_none() {
            return Vec::new();
        }
    }

    let id = *next_id;
    *next_id = next_id.wrapping_add(1);
    if let Some(conn) = transport.as_mut() {
        match tokio::time::timeout(timeout, conn.render(id, input)).await {
            Ok(Ok(output)) => return parse_ansi_line_slice(&output.lines),
            Ok(Err(err)) => {
                tracing::debug!(
                    error = %format_args!("{err:#}"),
                    "statusline plugin render failed; reconnecting"
                );
            }
            Err(_) => {
                tracing::debug!("statusline plugin render timed out; reconnecting");
            }
        }
    }

    let (conn, missing) = connect().await;
    *binary_missing |= missing;
    *transport = conn;
    let retry_id = *next_id;
    *next_id = next_id.wrapping_add(1);
    if let Some(conn) = transport.as_mut() {
        match tokio::time::timeout(timeout, conn.render(retry_id, input)).await {
            Ok(Ok(output)) => return parse_ansi_line_slice(&output.lines),
            Ok(Err(err)) => {
                tracing::debug!(
                    error = %format_args!("{err:#}"),
                    "statusline plugin render failed after reconnect"
                );
            }
            Err(_) => {
                tracing::debug!("statusline plugin render timed out after reconnect");
            }
        }
    } else {
        tracing::debug!("statusline plugin reconnect failed");
    }

    *transport = None;
    Vec::new()
}

async fn connect_transport(binary_missing: &mut bool) -> Option<PluginTransport> {
    let socket_path = resolve_socket_path();
    connect_transport_with(
        &socket_path,
        || resolve_plugin_binary(PLUGIN_BINARY_BASE),
        binary_missing,
    )
    .await
}

async fn connect_transport_with<F>(
    socket_path: &Path,
    discover: F,
    binary_missing: &mut bool,
) -> Option<PluginTransport>
where
    F: FnOnce() -> Option<PathBuf>,
{
    match UnixStream::connect(socket_path).await {
        Ok(stream) => Some(unix_transport(stream)),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            let Some(bin) = discover() else {
                *binary_missing = true;
                return None;
            };

            if spawn_detached_daemon(&bin, socket_path).is_ok() {
                for _ in 0..SOCKET_CONNECT_ATTEMPTS {
                    tokio::time::sleep(SOCKET_CONNECT_BACKOFF).await;
                    if let Ok(stream) = UnixStream::connect(socket_path).await {
                        return Some(unix_transport(stream));
                    }
                }
            }

            spawn_stdio_transport(&bin)
        }
        Err(_) => {
            let Some(bin) = discover() else {
                *binary_missing = true;
                return None;
            };
            spawn_stdio_transport(&bin)
        }
    }
}

fn unix_transport(stream: UnixStream) -> PluginTransport {
    let (read_half, write_half) = stream.into_split();
    PluginTransport::UnixSocket {
        reader: BufReader::new(read_half),
        writer: write_half,
    }
}

fn spawn_detached_daemon(bin: &Path, socket_path: &Path) -> std::io::Result<()> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("--socket")
        .arg(socket_path)
        .args(["--idle-timeout", DAEMON_IDLE_TIMEOUT_SECS])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(false);
    _ = cmd.spawn()?;
    Ok(())
}

fn spawn_stdio_transport(bin: &Path) -> Option<PluginTransport> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let writer = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    Some(PluginTransport::StdioChild {
        _child: Box::new(child),
        reader: BufReader::new(stdout),
        writer,
    })
}

fn resolve_socket_path() -> PathBuf {
    let uid = current_uid();
    resolve_socket_path_from(
        env::var_os("OX_STATUSLINE_SOCK").map(PathBuf::from),
        env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        env::var_os("TMPDIR").map(PathBuf::from),
        &uid,
    )
}

fn resolve_socket_path_from(
    ox_sock: Option<PathBuf>,
    xdg_runtime_dir: Option<PathBuf>,
    tmpdir: Option<PathBuf>,
    uid: &str,
) -> PathBuf {
    if let Some(sock) = ox_sock.filter(|p| !p.as_os_str().is_empty()) {
        return sock;
    }
    if let Some(runtime_dir) = xdg_runtime_dir.filter(|p| !p.as_os_str().is_empty()) {
        return runtime_dir.join("ox").join("statusline.sock");
    }
    let base = tmpdir
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("ox-{uid}")).join("statusline.sock")
}

fn current_uid() -> String {
    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return meta.uid().to_string();
    }
    if let Ok(uid) = env::var("UID")
        && !uid.is_empty()
    {
        return uid;
    }
    if let Ok(output) = std::process::Command::new("id").arg("-u").output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return text;
        }
    }
    "0".to_owned()
}

#[cfg(test)]
mod tests;
