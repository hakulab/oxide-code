//! Background statusline refresher talking to `ox-plugin-statusline` or a custom command.

use std::env;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_core::plugin::resolve_plugin_binary;
use ox_jsonrpc::unix::connect_verified;
use ox_jsonrpc::{Request, send_request};
use ox_sys::process::ProcessGroupChild;
use serde::Deserialize;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::app::App;
use crate::render::statusline::{
    MAX_HIT_REGIONS, RenderedStatusline, StatusLineInput, StatusLineOutput, SurfaceHitRegion,
    parse_ansi_lines, run_statusline_command,
};

const PLUGIN_BINARY_BASE: &str = "ox-plugin-statusline";
const DAEMON_IDLE_TIMEOUT_SECS: &str = "30";
const SOCKET_CONNECT_ATTEMPTS: usize = 5;
const SOCKET_CONNECT_BACKOFF: Duration = Duration::from_millis(20);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
const RPC_RENDER_TIMEOUT: Duration = Duration::from_secs(5);

struct PluginWorkerRequest {
    input: StatusLineInput,
    reply_tx: mpsc::UnboundedSender<RenderedStatusline>,
}

pub(super) struct StatuslineRefresher {
    result_tx: mpsc::UnboundedSender<RenderedStatusline>,
    pub(super) result_rx: mpsc::UnboundedReceiver<RenderedStatusline>,
    pub(super) in_flight: bool,
    last_sent: Option<(Option<Vec<String>>, StatusLineInput)>,
    pending_input: Option<(Option<Vec<String>>, StatusLineInput)>,
    resize_debounce: Option<(Instant, Option<Vec<String>>, StatusLineInput)>,
    worker_tx: Option<mpsc::UnboundedSender<PluginWorkerRequest>>,
    spawn_worker: fn() -> mpsc::UnboundedSender<PluginWorkerRequest>,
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
            spawn_worker: spawn_plugin_worker,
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
            && self
                .last_sent
                .as_ref()
                .is_some_and(|(cmd, prev)| cmd == &command && prev == &input)
        {
            return;
        }

        if let Some((prev_cmd, prev)) = self.last_sent.as_ref()
            && prev_cmd == &command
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
        self.last_sent = Some((command.clone(), input.clone()));
        self.in_flight = true;

        if let Some(cmd) = command {
            let tx = self.result_tx.clone();
            tokio::spawn(async move {
                let lines = match run_statusline_command(&cmd, &input, RPC_RENDER_TIMEOUT).await {
                    Ok(raw) => parse_ansi_lines(raw.lines()),
                    Err(err) => {
                        tracing::debug!(
                            error = %format_args!("{err:#}"),
                            "custom statusline command failed"
                        );
                        Vec::new()
                    }
                };
                _ = tx.send(RenderedStatusline::from_lines(lines));
            });
            return;
        }

        let spawn_worker = self.spawn_worker;
        let worker_tx = self.worker_tx.get_or_insert_with(spawn_worker);
        let req = PluginWorkerRequest {
            input,
            reply_tx: self.result_tx.clone(),
        };
        if let Err(mpsc::error::SendError(retry_req)) = worker_tx.send(req) {
            let fresh = spawn_worker();
            _ = fresh.send(retry_req);
            self.worker_tx = Some(fresh);
        }
    }
}

fn is_width_only_change(prev: &StatusLineInput, next: &StatusLineInput) -> bool {
    let StatusLineInput {
        cwd,
        model,
        reasoning_effort,
        context,
        cost_usd,
        today_cost_usd,
        output_tokens_per_sec,
        status,
        session_mode,
        active_tasks,
        width,
        expanded,
        transcript_view,
        view_hints,
        theme,
        glyphs,
        config,
    } = prev;
    *width != next.width
        && *cwd == next.cwd
        && *model == next.model
        && *reasoning_effort == next.reasoning_effort
        && *context == next.context
        && *cost_usd == next.cost_usd
        && *today_cost_usd == next.today_cost_usd
        && *output_tokens_per_sec == next.output_tokens_per_sec
        && *status == next.status
        && *session_mode == next.session_mode
        && *active_tasks == next.active_tasks
        && *expanded == next.expanded
        && *transcript_view == next.transcript_view
        && *view_hints == next.view_hints
        && *theme == next.theme
        && *glyphs == next.glyphs
        && *config == next.config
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
        _child: Box<ProcessGroupChild>,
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
        .map_err(|err| anyhow!("statusline render RPC error: {err:?}"))?;
    decode_statusline_output(result)
}

#[derive(Deserialize)]
struct RawStatusLineOutput {
    lines: Vec<String>,
    #[serde(default)]
    regions: Vec<serde_json::Value>,
}

fn decode_statusline_output(result: serde_json::Value) -> Result<StatusLineOutput> {
    let raw: RawStatusLineOutput =
        serde_json::from_value(result).context("deserialize statusline render output")?;
    let mut regions = Vec::new();
    for (index, value) in raw.regions.into_iter().take(MAX_HIT_REGIONS).enumerate() {
        match serde_json::from_value::<SurfaceHitRegion>(value) {
            Ok(region) => regions.push(region),
            Err(err) => {
                tracing::debug!(
                    index,
                    error = %err,
                    "skipping unrecognized statusline hit region"
                );
            }
        }
    }
    Ok(StatusLineOutput {
        lines: raw.lines,
        regions,
    })
}

async fn plugin_worker_loop(mut rx: mpsc::UnboundedReceiver<PluginWorkerRequest>) {
    let mut transport: Option<PluginTransport> = None;
    let mut next_id: u64 = 1;
    let mut binary_missing = false;

    while let Some(req) = rx.recv().await {
        if binary_missing {
            _ = req.reply_tx.send(RenderedStatusline::default());
            continue;
        }

        let rendered = render_with_reconnect(
            &mut transport,
            &mut next_id,
            &mut binary_missing,
            &req.input,
        )
        .await;
        _ = req.reply_tx.send(rendered);
    }
}

async fn render_with_reconnect(
    transport: &mut Option<PluginTransport>,
    next_id: &mut u64,
    binary_missing: &mut bool,
    input: &StatusLineInput,
) -> RenderedStatusline {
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
) -> RenderedStatusline
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = (Option<PluginTransport>, bool)>,
{
    for attempt in 0..2 {
        if transport.is_none() {
            let (conn, missing) = connect().await;
            *binary_missing |= missing;
            *transport = conn;
            if transport.is_none() {
                if attempt > 0 {
                    tracing::debug!("statusline plugin reconnect failed");
                }
                return RenderedStatusline::default();
            }
        }

        let id = *next_id;
        *next_id = next_id.wrapping_add(1);
        if let Some(conn) = transport.as_mut() {
            match tokio::time::timeout(timeout, conn.render(id, input)).await {
                Ok(Ok(output)) => return RenderedStatusline::from_output(&output),
                Ok(Err(err)) => {
                    tracing::debug!(
                        attempt,
                        error = %format_args!("{err:#}"),
                        "statusline plugin render failed"
                    );
                }
                Err(_) => {
                    tracing::debug!(attempt, "statusline plugin render timed out");
                }
            }
        }
        *transport = None;
    }

    RenderedStatusline::default()
}

async fn connect_transport(binary_missing: &mut bool) -> Option<PluginTransport> {
    let socket_path = resolve_socket_path();
    connect_transport_with(
        &socket_path,
        connect_verified,
        || resolve_plugin_binary(PLUGIN_BINARY_BASE),
        binary_missing,
    )
    .await
}

async fn connect_transport_with<C, F>(
    socket_path: &Path,
    mut connect: C,
    discover: F,
    binary_missing: &mut bool,
) -> Option<PluginTransport>
where
    C: AsyncFnMut(&Path) -> std::io::Result<UnixStream>,
    F: FnOnce() -> Option<PathBuf>,
{
    let initial_err = match connect(socket_path).await {
        Ok(stream) => return Some(unix_transport(stream)),
        Err(err) => err,
    };

    let Some(bin) = discover() else {
        *binary_missing = true;
        return None;
    };

    match initial_err.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
            if spawn_detached_daemon(&bin, socket_path).is_ok() {
                for _ in 0..SOCKET_CONNECT_ATTEMPTS {
                    tokio::time::sleep(SOCKET_CONNECT_BACKOFF).await;
                    match connect(socket_path).await {
                        Ok(stream) => return Some(unix_transport(stream)),

                        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                            tracing::warn!(
                                socket = %socket_path.display(),
                                error = %err,
                                "statusline socket permission or peer UID check failed, falling back to stdio"
                            );
                            break;
                        }

                        Err(_) => {}
                    }
                }
            }
        }

        ErrorKind::PermissionDenied => {
            tracing::warn!(
                socket = %socket_path.display(),
                error = %initial_err,
                "statusline socket permission or peer UID check failed, falling back to stdio"
            );
        }

        _ => {}
    }

    spawn_stdio_transport(&bin)
}

fn unix_transport(stream: UnixStream) -> PluginTransport {
    let (read_half, write_half) = stream.into_split();
    PluginTransport::UnixSocket {
        reader: BufReader::new(read_half),
        writer: write_half,
    }
}

fn spawn_detached_daemon(bin: &Path, socket_path: &Path) -> std::io::Result<()> {
    // Intentionally detached in its own process group without kill-on-drop so the shared
    // statusline daemon outlives the TUI and exits on its own idle timeout.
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
        .stderr(Stdio::null());
    let mut child = ProcessGroupChild::spawn(&mut cmd).ok()?;
    let writer = child.take_stdin()?;
    let stdout = child.take_stdout()?;
    Some(PluginTransport::StdioChild {
        _child: Box::new(child),
        reader: BufReader::new(stdout),
        writer,
    })
}

fn resolve_socket_path() -> PathBuf {
    let uid = current_uid();
    let xdg_runtime_dir = env::var_os("XDG_RUNTIME_DIR");
    resolve_socket_path_from(
        env::var_os("OX_STATUSLINE_SOCK").map(PathBuf::from),
        xdg_runtime_dir.as_deref(),
        env::var_os("TMPDIR").map(PathBuf::from),
        &uid,
    )
}

fn resolve_socket_path_from(
    ox_sock: Option<PathBuf>,
    xdg_runtime_dir: Option<&OsStr>,
    tmpdir: Option<PathBuf>,
    uid: &str,
) -> PathBuf {
    if let Some(sock) = ox_sock.filter(|p| !p.as_os_str().is_empty()) {
        return sock;
    }
    if let Some(runtime_dir) = ox_sys::xdg::runtime_dir_from(xdg_runtime_dir) {
        return runtime_dir.join("ox").join("statusline.sock");
    }
    let base = tmpdir
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("ox-{uid}")).join("statusline.sock")
}

fn current_uid() -> String {
    rustix::process::geteuid().as_raw().to_string()
}

#[cfg(test)]
mod tests;
