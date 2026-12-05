//! Local Unix-socket clipboard bridge server for `ox clip-serve`.

use std::env;
use std::path::PathBuf;

use anyhow::Result;

/// Resolves the default Unix socket path for `ox clip-serve`.
#[must_use]
pub(crate) fn default_socket_path() -> PathBuf {
    let xdg = env::var("XDG_RUNTIME_DIR").ok();
    default_socket_path_from(xdg.as_deref())
}

#[must_use]
fn default_socket_path_from(xdg_runtime_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir).join("ox-clip.sock");
    }
    PathBuf::from("/tmp/ox-clip.sock")
}

/// Runs `ox clip-serve`, binding a `0600` Unix domain socket and serving local OS clipboard
/// contents to connected clients (for example over `ssh -R`).
#[cfg(unix)]
pub(crate) async fn run_clip_serve(socket: Option<PathBuf>) -> Result<()> {
    let socket_path = socket.unwrap_or_else(default_socket_path);
    let listener = bind_clipboard_listener(&socket_path)?;
    eprintln!(
        "ox clip-serve listening on {} (mode 0600)\n\
         Forward over SSH with: ssh -R ~/.cache/ox/clip.sock:{} <host>",
        socket_path.display(),
        socket_path.display()
    );

    serve_loop(&listener, &socket_path).await
}

#[cfg(unix)]
fn bind_clipboard_listener(socket_path: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

    use anyhow::{Context as _, bail};

    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory for socket {}",
                socket_path.display()
            )
        })?;
    }

    if let Ok(meta) = fs::symlink_metadata(socket_path) {
        if meta.file_type().is_socket() {
            fs::remove_file(socket_path).with_context(|| {
                format!(
                    "failed to remove stale clipboard socket {}",
                    socket_path.display()
                )
            })?;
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
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .await
        .context("failed to read clipboard request line")?;
    if read == 0 {
        return Ok(());
    }

    let mut response_buf = Vec::new();
    if line.trim() == "GET" {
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

    stream
        .write_all(&response_buf)
        .await
        .context("failed to write clipboard response")?;
    stream
        .flush()
        .await
        .context("failed to flush clipboard response")?;
    Ok(())
}

/// Runs `ox clip-serve` on non-Unix platforms (returns a clear unsupported-platform error).
#[cfg(not(unix))]
pub(crate) async fn run_clip_serve(_socket: Option<PathBuf>) -> Result<()> {
    anyhow::bail!("`ox clip-serve` is only supported on Unix platforms")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_socket_path_uses_xdg_runtime_dir_or_tmp() {
        assert_eq!(
            default_socket_path_from(Some("/run/user/1000")),
            PathBuf::from("/run/user/1000/ox-clip.sock")
        );
        assert_eq!(
            default_socket_path_from(Some("   ")),
            PathBuf::from("/tmp/ox-clip.sock")
        );
        assert_eq!(
            default_socket_path_from(None),
            PathBuf::from("/tmp/ox-clip.sock")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_clipboard_listener_sets_0600_and_serves_round_trip() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("clip.sock");
        let listener = bind_clipboard_listener(&sock).expect("bind listener");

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
                Ok(Ok(ox_tui::ClipboardContent::Image {
                    media_type: "image/png".into(),
                    bytes: png,
                }))
            })
            .await
            .expect("handle 1");

            let (stream, _) = listener.accept().await.expect("accept 2");
            handle_connection(stream, || async move {
                Ok(Ok(ox_tui::ClipboardContent::Text("from clip-serve".into())))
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
            ox_tui::ClipboardContent::Image {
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
        assert_eq!(
            txt,
            ox_tui::ClipboardContent::Text("from clip-serve".into())
        );

        server_task.await.expect("server task");
    }
}
