//! Browser launcher and `file://` URI formatting for generated HTML reports.

use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::pin::Pin;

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
        Box::pin(ox_sys::process::open_in_browser(path))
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

fn is_uri_path_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/')
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ox_sys::process::{DEFAULT_LAUNCHER_WAIT_TIMEOUT, open_with_program};

    use super::file_uri_from_path;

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

    #[tokio::test]
    async fn launch_with_program_handles_success_failure_and_missing_binary() {
        open_with_program(
            "true",
            Path::new("/tmp/report.html"),
            DEFAULT_LAUNCHER_WAIT_TIMEOUT,
        )
        .await
        .expect("true should succeed");

        let err = open_with_program(
            "false",
            Path::new("/tmp/report.html"),
            DEFAULT_LAUNCHER_WAIT_TIMEOUT,
        )
        .await
        .expect_err("false should report non-zero exit");
        assert!(err.to_string().contains("exited with status"));

        let missing = open_with_program(
            "ox-nonexistent-report-launcher-binary",
            Path::new("/tmp/report.html"),
            DEFAULT_LAUNCHER_WAIT_TIMEOUT,
        )
        .await
        .expect_err("missing binary should fail to spawn");
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }
}
