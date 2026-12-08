//! Background statusline refresher talking to `ox-plugin-statusline` or a custom command.

use std::env;
#[cfg(unix)]
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use ox_jsonrpc::{Request, Response, read_line, write_message};
use ratatui::text::Line;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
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
#[cfg(unix)]
const DAEMON_IDLE_TIMEOUT_SECS: &str = "30";
#[cfg(unix)]
const SOCKET_CONNECT_ATTEMPTS: usize = 5;
#[cfg(unix)]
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
    #[cfg(unix)]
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
    async fn render(&mut self, id: u64, input: &StatusLineInput) -> Result<StatusLineOutput, ()> {
        match self {
            #[cfg(unix)]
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
) -> Result<StatusLineOutput, ()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let params = serde_json::to_value(input).map_err(|_| ())?;
    let request = Request::new(id, "render", params);
    write_message(writer, &request).await.map_err(|_| ())?;

    let line = read_line(reader).await.map_err(|_| ())?.ok_or(())?;
    let response: Response = serde_json::from_str(&line).map_err(|_| ())?;
    let result = response.into_result().map_err(|_| ())?;
    serde_json::from_value(result).map_err(|_| ())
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
    if let Some(conn) = transport.as_mut()
        && let Ok(Ok(output)) = tokio::time::timeout(timeout, conn.render(id, input)).await
    {
        return parse_ansi_line_slice(&output.lines);
    }

    let (conn, missing) = connect().await;
    *binary_missing |= missing;
    *transport = conn;
    let retry_id = *next_id;
    *next_id = next_id.wrapping_add(1);
    if let Some(conn) = transport.as_mut()
        && let Ok(Ok(output)) = tokio::time::timeout(timeout, conn.render(retry_id, input)).await
    {
        return parse_ansi_line_slice(&output.lines);
    }

    *transport = None;
    tracing::debug!("statusline plugin render failed after reconnect");
    Vec::new()
}

#[cfg(unix)]
async fn connect_transport(binary_missing: &mut bool) -> Option<PluginTransport> {
    let socket_path = resolve_socket_path();
    connect_transport_with(&socket_path, discover_statusline_binary, binary_missing).await
}

#[cfg(unix)]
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

#[cfg(not(unix))]
async fn connect_transport(binary_missing: &mut bool) -> Option<PluginTransport> {
    let Some(bin) = discover_statusline_binary() else {
        *binary_missing = true;
        return None;
    };
    spawn_stdio_transport(&bin)
}

#[cfg(unix)]
fn unix_transport(stream: UnixStream) -> PluginTransport {
    let (read_half, write_half) = stream.into_split();
    PluginTransport::UnixSocket {
        reader: BufReader::new(read_half),
        writer: write_half,
    }
}

#[cfg(unix)]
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

fn discover_statusline_binary() -> Option<PathBuf> {
    let bin_name = format!("{PLUGIN_BINARY_BASE}{}", env::consts::EXE_SUFFIX);

    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&bin_name);
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }

    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(&bin_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
fn resolve_socket_path() -> PathBuf {
    let uid = current_uid();
    resolve_socket_path_from(
        env::var_os("OX_STATUSLINE_SOCK").map(PathBuf::from),
        env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        env::var_os("TMPDIR").map(PathBuf::from),
        &uid,
    )
}

#[cfg(unix)]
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

#[cfg(unix)]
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
mod tests {
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::time::Duration;

    #[cfg(unix)]
    use ox_jsonrpc::{Response, read_line, write_message};
    #[cfg(unix)]
    use serde_json::json;
    #[cfg(unix)]
    use tempfile::TempDir;
    #[cfg(unix)]
    use tokio::io::BufReader;
    #[cfg(unix)]
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    #[cfg(unix)]
    use super::{
        PluginTransport, connect_transport_with, is_executable_file, render_with_reconnect_using,
        resolve_socket_path_from, spawn_stdio_transport, unix_transport,
    };
    use super::{StatuslineRefresher, is_width_only_change};
    use crate::app::App;
    use crate::render::statusline::StatusLineConfig;
    #[cfg(unix)]
    use crate::test_support::line_text;

    #[cfg(unix)]
    fn write_executable_script(dir: &TempDir, name: &str, body: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, body).expect("write mock script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path
    }

    #[cfg(unix)]
    #[test]
    fn resolve_socket_path_prefers_env_then_xdg_then_tmpdir() {
        let explicit = resolve_socket_path_from(
            Some(PathBuf::from("/custom/ox.sock")),
            Some(PathBuf::from("/run/user/1000")),
            Some(PathBuf::from("/var/tmp")),
            "1000",
        );
        assert_eq!(explicit, PathBuf::from("/custom/ox.sock"));

        let xdg = resolve_socket_path_from(
            None,
            Some(PathBuf::from("/run/user/1000")),
            Some(PathBuf::from("/var/tmp")),
            "1000",
        );
        assert_eq!(xdg, PathBuf::from("/run/user/1000/ox/statusline.sock"));

        let tmp = resolve_socket_path_from(
            Some(PathBuf::new()),
            None,
            Some(PathBuf::from("/var/tmp")),
            "501",
        );
        assert_eq!(tmp, PathBuf::from("/var/tmp/ox-501/statusline.sock"));

        let fallback = resolve_socket_path_from(None, None, None, "501");
        assert_eq!(fallback, PathBuf::from("/tmp/ox-501/statusline.sock"));
    }

    #[test]
    fn width_only_change_detects_pure_resize() {
        let mut app = App::new("gemini-4-hydrogen");
        let a = app.statusline_input(80);
        let b = app.statusline_input(100);
        assert!(is_width_only_change(&a, &b));
        assert!(!is_width_only_change(&a, &a));

        app.set_expanded(true);
        let c = app.statusline_input(100);
        assert!(!is_width_only_change(&a, &c));
    }

    #[tokio::test]
    async fn refresher_skips_when_disabled_and_debounces_width_only_changes() {
        let disabled = App::new("gemini-4-hydrogen").with_statusline(StatusLineConfig::disabled());
        let mut refresher = StatuslineRefresher::new();
        refresher.poll_refresh(&disabled, 80);
        assert!(!refresher.in_flight);
        assert!(refresher.debounce_deadline().is_none());

        let cmd = vec!["sh".into(), "-c".into(), "printf 'ok'".into()];
        let mut app =
            App::new("gemini-4-hydrogen").with_statusline(StatusLineConfig::with_command(cmd));
        refresher.poll_refresh(&app, 80);
        assert!(refresher.in_flight);
        assert!(refresher.debounce_deadline().is_none());

        refresher.poll_refresh(&app, 80);
        assert!(refresher.pending_input.is_none());

        refresher.poll_refresh(&app, 100);
        assert!(refresher.debounce_deadline().is_some());
        refresher.poll_refresh(&app, 100);
        assert!(refresher.debounce_deadline().is_some());

        refresher.flush_resize_debounce();
        assert!(refresher.debounce_deadline().is_none());
        assert!(refresher.pending_input.is_some());

        refresher.poll_refresh(&app, 100);
        assert!(refresher.pending_input.is_some());

        let first = refresher.result_rx.recv().await.expect("first result");
        assert_eq!(first.len(), 1);
        refresher.complete_in_flight();
        assert!(refresher.in_flight);
        let second = refresher.result_rx.recv().await.expect("second result");
        assert_eq!(second.len(), 1);
        refresher.complete_in_flight();
        assert!(!refresher.in_flight);

        refresher.flush_resize_debounce();
        assert!(!refresher.in_flight);

        app.set_expanded(true);
        refresher.poll_refresh(&app, 120);
        assert!(refresher.in_flight);
        _ = refresher.result_rx.recv().await;
        refresher.complete_in_flight();

        refresher.poll_refresh(&app, 140);
        assert!(refresher.debounce_deadline().is_some());
        refresher.flush_resize_debounce();
        assert!(refresher.in_flight);
        _ = refresher.result_rx.recv().await;
        refresher.complete_in_flight();

        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        drop(closed_rx);
        refresher.worker_tx = Some(closed_tx);
        let default_app = App::new("gemini-4-hydrogen");
        refresher.poll_refresh(&default_app, 80);
        assert!(refresher.in_flight);
        _ = refresher.result_rx.recv().await;
        refresher.complete_in_flight();
    }

    #[cfg(unix)]
    #[test]
    fn executable_file_check_rejects_missing_dir_and_non_executable() {
        let dir = TempDir::new().expect("tempdir");
        assert!(!is_executable_file(dir.path()));
        assert!(!is_executable_file(&dir.path().join("missing")));

        let plain = dir.path().join("plain");
        fs::write(&plain, "hi").expect("write file");
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        assert!(!is_executable_file(&plain));

        let exec = write_executable_script(&dir, "exec", "#!/bin/sh\nexit 0\n");
        assert!(is_executable_file(&exec));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_transport_renders_reconnects_once_and_recovers_from_timeout() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("statusline.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");

        let server = tokio::spawn(async move {
            let (stream1, _) = listener.accept().await.expect("accept client 1");
            let (r1, mut w1) = stream1.into_split();
            let mut r1 = BufReader::new(r1);
            let req1 = read_line(&mut r1).await.expect("read req 1").expect("eof");
            assert!(req1.contains("\"render\""));
            write_message(
                &mut w1,
                &Response::ok(
                    1,
                    json!({ "lines": [concat!("\x1b[32m", "from-socket\x1b[0m")] }),
                ),
            )
            .await
            .expect("write resp 1");
            drop((r1, w1));

            let (stream2, _) = listener.accept().await.expect("accept client 2");
            let (r2, mut w2) = stream2.into_split();
            let mut r2 = BufReader::new(r2);
            _ = read_line(&mut r2).await.expect("read req 2");
            write_message(
                &mut w2,
                &Response::ok(2, json!({ "lines": ["reconnected"] })),
            )
            .await
            .expect("write resp 2");
            drop((r2, w2));

            let (_stalled1, _) = listener.accept().await.expect("accept stalled 1");
            let (_stalled2, _) = listener.accept().await.expect("accept stalled 2");
            tokio::time::sleep(Duration::from_millis(250)).await;
        });

        let app = App::new("gemini-4-hydrogen");
        let input = app.statusline_input(80);
        let mut transport: Option<PluginTransport> = None;
        let mut next_id = 1_u64;
        let mut binary_missing = false;

        let sock_for_connect = sock_path.clone();
        let connect = || {
            let path = sock_for_connect.clone();
            async move {
                (
                    tokio::net::UnixStream::connect(&path)
                        .await
                        .ok()
                        .map(unix_transport),
                    false,
                )
            }
        };

        let first = render_with_reconnect_using(
            &mut transport,
            &mut next_id,
            &mut binary_missing,
            &input,
            Duration::from_secs(2),
            connect,
        )
        .await;
        assert_eq!(first.len(), 1);
        assert_eq!(line_text(&first[0]), "from-socket");

        let second = render_with_reconnect_using(
            &mut transport,
            &mut next_id,
            &mut binary_missing,
            &input,
            Duration::from_secs(2),
            connect,
        )
        .await;
        assert_eq!(second.len(), 1);
        assert_eq!(line_text(&second[0]), "reconnected");

        transport = None;
        let timed_out = render_with_reconnect_using(
            &mut transport,
            &mut next_id,
            &mut binary_missing,
            &input,
            Duration::from_millis(50),
            connect,
        )
        .await;
        assert_eq!(timed_out.len(), 0);
        assert!(transport.is_none());

        server.await.expect("server task finished");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_transport_with_handles_daemon_spawn_stdio_fallback_and_missing_binary() {
        let dir = TempDir::new().expect("tempdir");
        let app = App::new("gemini-4-hydrogen");
        let input = app.statusline_input(80);

        let mut missing = false;
        let absent_sock = dir.path().join("absent.sock");
        let none = connect_transport_with(&absent_sock, || None, &mut missing).await;
        assert!(none.is_none());
        assert!(missing);

        let stdio_script = write_executable_script(
            &dir,
            "mock-statusline",
            concat!(
                "#!/bin/sh\n",
                "if [ \"$1\" = \"--socket\" ]; then exit 1; fi\n",
                "read line\n",
                "printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"lines\":[\"from-stdio\"]}}\\n'\n",
            ),
        );

        let mut missing_flag = false;
        let mut fallback = connect_transport_with(
            &absent_sock,
            || Some(stdio_script.clone()),
            &mut missing_flag,
        )
        .await
        .expect("fallback stdio transport");
        assert!(!missing_flag);
        let output = fallback.render(1, &input).await.expect("stdio render");
        assert_eq!(output.lines, vec!["from-stdio"]);

        let non_socket = dir.path().join("not-a-socket");
        fs::write(&non_socket, "plain").expect("write non-socket file");
        let mut non_sock_missing = false;
        let direct_fallback = connect_transport_with(
            &non_socket,
            || Some(stdio_script.clone()),
            &mut non_sock_missing,
        )
        .await;
        assert!(direct_fallback.is_some());
        assert!(!non_sock_missing);

        let mut non_sock_absent = false;
        let none_non_sock =
            connect_transport_with(&non_socket, || None, &mut non_sock_absent).await;
        assert!(none_non_sock.is_none());
        assert!(non_sock_absent);

        let direct_stdio = spawn_stdio_transport(&stdio_script);
        assert!(direct_stdio.is_some());
    }
}
