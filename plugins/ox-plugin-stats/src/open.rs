//! Browser launcher and terminal hyperlink formatting for generated HTML reports.

use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

const LAUNCHER_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

/// Opens a generated report file in the user's browser or default viewer.
pub(crate) trait ReportLauncher: Send + Sync {
    fn open<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;
}

/// Platform browser launcher backed by `open` on macOS and `xdg-open` elsewhere.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct OsReportLauncher;

impl ReportLauncher for OsReportLauncher {
    fn open<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(launch_with_program(platform_open_program(), path))
    }
}

/// Converts an absolute filesystem path into an RFC 8089 `file://` URI.
pub(crate) fn file_uri_from_path(abs_path: &Path) -> String {
    let bytes = abs_path.as_os_str().as_bytes();
    let mut uri = String::with_capacity(bytes.len().saturating_add(16));
    uri.push_str("file://");
    if !bytes.starts_with(b"/") {
        uri.push('/');
    }
    for &byte in bytes {
        if is_uri_path_unreserved(byte) {
            uri.push(char::from(byte));
        } else {
            _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

/// Wraps a `file://` URI in an OSC 8 terminal hyperlink sequence.
pub(crate) fn format_osc8_link(file_uri: &str) -> String {
    format!("\x1b]8;;{file_uri}\x1b\\{file_uri}\x1b]8;;\x1b\\")
}

#[cfg(target_os = "macos")]
fn platform_open_program() -> &'static str {
    "open"
}

#[cfg(not(target_os = "macos"))]
fn platform_open_program() -> &'static str {
    "xdg-open"
}

async fn launch_with_program(program: &str, path: &Path) -> io::Result<()> {
    let mut child = Command::new(program)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()?;

    match tokio::time::timeout(LAUNCHER_WAIT_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(io::Error::other(format!(
            "{program} exited with status {status}"
        ))),
        Ok(Err(err)) => Err(err),
        Err(_elapsed) => {
            // Reap the detached launcher in the background so it never becomes a zombie.
            _ = tokio::spawn(async move {
                _ = child.wait().await;
            });
            Ok(())
        }
    }
}

fn is_uri_path_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/')
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{file_uri_from_path, format_osc8_link, launch_with_program};

    #[test]
    fn file_uri_from_path_encodes_reserved_and_utf8_bytes() {
        let cases = [
            (
                "/tmp/stats-report-30d.html",
                "file:///tmp/stats-report-30d.html",
            ),
            (
                "/tmp/my reports/a#b?c%20d.html",
                "file:///tmp/my%20reports/a%23b%3Fc%2520d.html",
            ),
            (
                "/tmp/café/report_1~2.html",
                "file:///tmp/caf%C3%A9/report_1~2.html",
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(
                file_uri_from_path(Path::new(input)),
                expected,
                "input={input}"
            );
        }
    }

    #[test]
    fn format_osc8_link_wraps_uri_with_st_terminator() {
        let uri = "file:///tmp/report.html";
        let link = format_osc8_link(uri);
        assert_eq!(
            link,
            "\x1b]8;;file:///tmp/report.html\x1b\\file:///tmp/report.html\x1b]8;;\x1b\\"
        );
    }

    #[tokio::test]
    async fn launch_with_program_handles_success_failure_and_missing_binary() {
        launch_with_program("true", Path::new("/tmp/report.html"))
            .await
            .expect("true should succeed");

        let err = launch_with_program("false", Path::new("/tmp/report.html"))
            .await
            .expect_err("false should report non-zero exit");
        assert!(err.to_string().contains("exited with status"));

        let missing = launch_with_program(
            "ox-nonexistent-report-launcher-binary",
            Path::new("/tmp/report.html"),
        )
        .await
        .expect_err("missing binary should fail to spawn");
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }
}
