//! Local Unix-socket clipboard bridge server for `ox clip-serve`.

use std::env;
use std::path::PathBuf;

use anyhow::Result;

#[cfg(unix)]
const MAX_REQUEST_LINE_BYTES: u64 = 64;

#[cfg(unix)]
const CONNECTION_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolves the default Unix socket path for `ox clip-serve`.
///
/// Prefers `$XDG_RUNTIME_DIR/ox-clip.sock`, then `$XDG_CACHE_HOME/ox/clip.sock`, then
/// `$HOME/.cache/ox/clip.sock`, falling back to `<temp_dir>/ox-clip/clip.sock`.
#[must_use]
pub(crate) fn default_socket_path() -> PathBuf {
    let xdg_runtime = env::var("XDG_RUNTIME_DIR").ok();
    let xdg_cache = env::var("XDG_CACHE_HOME").ok();
    let home = env::var("HOME").ok();
    default_socket_path_from(
        xdg_runtime.as_deref(),
        xdg_cache.as_deref(),
        home.as_deref(),
        &env::temp_dir(),
    )
}

#[must_use]
fn default_socket_path_from(
    xdg_runtime_dir: Option<&str>,
    xdg_cache_home: Option<&str>,
    home: Option<&str>,
    temp_dir: &std::path::Path,
) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir).join("ox-clip.sock");
    }
    if let Some(dir) = xdg_cache_home.map(str::trim).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir).join("ox").join("clip.sock");
    }
    if let Some(dir) = home.map(str::trim).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir)
            .join(".cache")
            .join("ox")
            .join("clip.sock");
    }
    temp_dir.join("ox-clip").join("clip.sock")
}

/// Runs `ox clip-serve`, binding a `0600` Unix domain socket and serving local OS clipboard
/// contents to connected clients (for example over `ssh -R`).
#[cfg(unix)]
pub(crate) async fn run_clip_serve(socket: Option<PathBuf>) -> Result<()> {
    let socket_path = socket.unwrap_or_else(default_socket_path);
    let listener = bind_clipboard_listener(&socket_path)?;
    eprintln!(
        "ox clip-serve listening on {} (mode 0600)\n\
         Forward over SSH with: ssh -R /run/user/<uid>/ox-clip.sock:{} <host>",
        socket_path.display(),
        socket_path.display()
    );

    serve_loop(&listener, &socket_path).await
}

#[cfg(unix)]
fn bind_clipboard_listener(socket_path: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    use std::os::unix::net::UnixStream as StdUnixStream;

    use anyhow::{Context as _, bail};

    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory for socket {}",
                socket_path.display()
            )
        })?;
        fs::set_permissions(parent, Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed to set mode 0700 on socket directory {}",
                parent.display()
            )
        })?;
    }

    if let Ok(meta) = fs::symlink_metadata(socket_path) {
        if meta.file_type().is_socket() {
            match StdUnixStream::connect(socket_path) {
                Ok(_) => {
                    bail!(
                        "another `ox clip-serve` instance is already listening on {}",
                        socket_path.display()
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(socket_path).with_context(|| {
                        format!(
                            "failed to remove stale clipboard socket {}",
                            socket_path.display()
                        )
                    })?;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "failed to probe existing clipboard socket {}",
                            socket_path.display()
                        )
                    });
                }
            }
        } else {
            bail!(
                "refusing to overwrite non-socket path {}",
                socket_path.display()
            );
        }
    }

    let listener = tokio::net::UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind clipboard socket {}", socket_path.display()))?;
    fs::set_permissions(socket_path, Permissions::from_mode(0o600)).with_context(|| {
        format!(
            "failed to set mode 0600 on clipboard socket {}",
            socket_path.display()
        )
    })?;
    Ok(listener)
}

#[cfg(unix)]
async fn serve_loop(
    listener: &tokio::net::UnixListener,
    socket_path: &std::path::Path,
) -> Result<()> {
    use anyhow::Context as _;

    loop {
        let (stream, _) = listener.accept().await.with_context(|| {
            format!(
                "failed to accept connection on clipboard socket {}",
                socket_path.display()
            )
        })?;
        tokio::spawn(async move {
            if let Err(err) = handle_connection(stream, || {
                tokio::task::spawn_blocking(ox_tui::read_local_clipboard)
            })
            .await
            {
                tracing::warn!(error = %format_args!("{err:#}"), "clipboard socket request failed");
            }
        });
    }
}

#[cfg(unix)]
async fn handle_connection<F, Fut>(mut stream: tokio::net::UnixStream, read_clip: F) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<
            Output = std::result::Result<Result<ox_tui::ClipboardContent>, tokio::task::JoinError>,
        >,
{
    use anyhow::Context as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let mut line = String::new();
    let read = {
        let mut reader = BufReader::new(&mut stream).take(MAX_REQUEST_LINE_BYTES);
        tokio::time::timeout(CONNECTION_IO_TIMEOUT, reader.read_line(&mut line))
            .await
            .context("timed out reading clipboard request line")?
            .context("failed to read clipboard request line")?
    };
    if read == 0 {
        return Ok(());
    }

    let mut response_buf = Vec::new();
    if line.ends_with('\n') && line.trim() == "GET" {
        match read_clip().await {
            Ok(Ok(content)) => {
                ox_tui::write_clipboard_socket_response(&mut response_buf, Ok(&content))
                    .context("failed to encode clipboard response")?;
            }
            Ok(Err(err)) => {
                let msg = format!("{err:#}");
                ox_tui::write_clipboard_socket_response(&mut response_buf, Err(&msg))
                    .context("failed to encode error response")?;
            }
            Err(err) => {
                let msg = format!("clipboard task failed: {err}");
                ox_tui::write_clipboard_socket_response(&mut response_buf, Err(&msg))
                    .context("failed to encode error response")?;
            }
        }
    } else {
        ox_tui::write_clipboard_socket_response(&mut response_buf, Err("unsupported command"))
            .context("failed to encode error response")?;
    }

    tokio::time::timeout(CONNECTION_IO_TIMEOUT, async {
        stream.write_all(&response_buf).await?;
        stream.flush().await
    })
    .await
    .context("timed out writing clipboard response")?
    .context("failed to write clipboard response")?;
    Ok(())
}

/// Runs `ox clip-serve` on non-Unix platforms (returns a clear unsupported-platform error).
#[cfg(not(unix))]
pub(crate) async fn run_clip_serve(_socket: Option<PathBuf>) -> Result<()> {
    anyhow::bail!("`ox clip-serve` is only supported on Unix platforms")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[cfg(unix)]
    use ox_tui::ClipboardContent;

    use super::*;

    #[test]
    fn default_socket_path_prefers_runtime_then_cache_then_home_then_private_temp() {
        let tmp = Path::new("/tmp");
        assert_eq!(
            default_socket_path_from(Some("/run/user/1000"), Some("/cache"), Some("/home/a"), tmp),
            PathBuf::from("/run/user/1000/ox-clip.sock")
        );
        assert_eq!(
            default_socket_path_from(Some("  "), Some("/cache"), Some("/home/a"), tmp),
            PathBuf::from("/cache/ox/clip.sock")
        );
        assert_eq!(
            default_socket_path_from(None, None, Some("/home/a"), tmp),
            PathBuf::from("/home/a/.cache/ox/clip.sock")
        );
        assert_eq!(
            default_socket_path_from(None, None, None, tmp),
            PathBuf::from("/tmp/ox-clip/clip.sock")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_clipboard_listener_sets_0600_and_serves_round_trip() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock_dir = dir.path().join("private");
        let sock = sock_dir.join("clip.sock");
        let listener = bind_clipboard_listener(&sock).expect("bind listener");

        let dir_mode = std::fs::symlink_metadata(&sock_dir)
            .expect("stat socket dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let mode = std::fs::symlink_metadata(&sock)
            .expect("stat socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let png = b"\x89PNG\r\n\x1a\nclip-serve-test".to_vec();
        let expected_png = png.clone();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept 1");
            handle_connection(stream, || async move {
                Ok(Ok(ClipboardContent::Image {
                    media_type: "image/png".into(),
                    bytes: png,
                }))
            })
            .await
            .expect("handle 1");

            let (stream, _) = listener.accept().await.expect("accept 2");
            handle_connection(stream, || async move {
                Ok(Ok(ClipboardContent::Text("from clip-serve".into())))
            })
            .await
            .expect("handle 2");
        });

        let sock_for_img = sock.clone();
        let img = tokio::task::spawn_blocking(move || {
            ox_tui::read_clipboard_from_socket(&sock_for_img, 1024 * 1024)
        })
        .await
        .expect("join img")
        .expect("read img");
        assert_eq!(
            img,
            ClipboardContent::Image {
                media_type: "image/png".into(),
                bytes: expected_png,
            }
        );

        let sock_for_txt = sock.clone();
        let txt = tokio::task::spawn_blocking(move || {
            ox_tui::read_clipboard_from_socket(&sock_for_txt, 1024 * 1024)
        })
        .await
        .expect("join txt")
        .expect("read txt");
        assert_eq!(txt, ClipboardContent::Text("from clip-serve".into()));

        server_task.await.expect("server task");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_clipboard_listener_refuses_non_socket_and_live_server() {
        let dir = tempfile::tempdir().expect("tempdir");

        let regular = dir.path().join("not-a-socket");
        std::fs::write(&regular, b"important").expect("write regular file");
        let err = bind_clipboard_listener(&regular).expect_err("must refuse regular file");
        assert!(err.to_string().contains("non-socket path"));
        assert_eq!(std::fs::read(&regular).expect("file intact"), b"important");

        let sock = dir.path().join("live.sock");
        let _live = bind_clipboard_listener(&sock).expect("bind first server");
        let err = bind_clipboard_listener(&sock).expect_err("must refuse live server");
        assert!(err.to_string().contains("already listening"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handle_connection_rejects_unsupported_command() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("cmd.sock");
        let listener = bind_clipboard_listener(&sock).expect("bind listener");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            handle_connection(stream, || async {
                Ok(Ok(ClipboardContent::Text("unused".into())))
            })
            .await
            .expect("handle unsupported");
        });

        let mut client = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("connect");
        client.write_all(b"SET foo\n").await.expect("write");
        client.flush().await.expect("flush");

        let mut resp = String::new();
        BufReader::new(&mut client)
            .read_line(&mut resp)
            .await
            .expect("read resp");
        assert!(resp.contains("unsupported command"));

        server.await.expect("server");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_clipboard_listener_replaces_stale_socket_and_handles_edge_connections() {
        use std::os::unix::net::UnixListener as StdUnixListener;

        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        assert!(!default_socket_path().as_os_str().is_empty());

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("stale.sock");
        {
            let _stale = StdUnixListener::bind(&sock).expect("bind stale");
        }
        let listener = bind_clipboard_listener(&sock).expect("replace stale socket");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept eof");
            handle_connection(stream, || async {
                Ok(Ok(ClipboardContent::Text("unused".into())))
            })
            .await
            .expect("handle eof");

            let (stream, _) = listener.accept().await.expect("accept err");
            handle_connection(stream, || async {
                Ok(Err(anyhow::anyhow!("clipboard read failed")))
            })
            .await
            .expect("handle err");

            let (stream, _) = listener.accept().await.expect("accept join err");
            handle_connection(stream, || {
                tokio::spawn(async {
                    panic!("simulated panic");
                })
            })
            .await
            .expect("handle join err");

            let (stream, _) = listener.accept().await.expect("accept oversized");
            handle_connection(stream, || async {
                Ok(Ok(ClipboardContent::Text("unused".into())))
            })
            .await
            .expect("handle oversized");
        });

        let eof_client = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("connect eof");
        drop(eof_client);

        let mut err_client = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("connect err");
        err_client.write_all(b"GET\n").await.expect("write GET");
        err_client.flush().await.expect("flush GET");
        let mut resp = String::new();
        BufReader::new(&mut err_client)
            .read_line(&mut resp)
            .await
            .expect("read err resp");
        assert!(resp.contains("clipboard read failed"));

        let mut panic_client = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("connect panic");
        panic_client.write_all(b"GET\n").await.expect("write GET");
        panic_client.flush().await.expect("flush GET");
        let mut panic_resp = String::new();
        BufReader::new(&mut panic_client)
            .read_line(&mut panic_resp)
            .await
            .expect("read panic resp");
        assert!(panic_resp.contains("clipboard task failed"));

        let mut long_client = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("connect long");
        long_client
            .write_all(&[b'A'; 128])
            .await
            .expect("write long");
        long_client.flush().await.expect("flush long");
        let mut long_resp = String::new();
        BufReader::new(&mut long_client)
            .read_line(&mut long_resp)
            .await
            .expect("read long resp");
        assert!(long_resp.contains("unsupported command"));

        server.await.expect("server");
    }
}
