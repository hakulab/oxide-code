//! Clipboard copy (OSC 52 + best-effort local OS write) and SSH-aware local OS clipboard read.

use std::env;
use std::io::{self, Read as _, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ox_core::attachments::infer_media_type;

#[cfg(any(test, target_os = "macos"))]
mod macos;
#[cfg(any(test, not(target_os = "macos")))]
mod unix;
#[cfg(any(test, not(target_os = "macos")))]
mod wsl;

/// Raw payload size threshold (75 KiB) above which some terminals truncate OSC 52 writes.
pub(crate) const OSC52_LARGE_PAYLOAD_BYTES: usize = 75 * 1024;

const SUPPORTED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const CLI_TIMEOUT: Duration = Duration::from_secs(5);
const CLI_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalMultiplexer {
    None,
    Tmux,
    Screen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopySummary {
    pub(crate) lines: usize,
    pub(crate) bytes: usize,
    /// Whether the raw payload exceeds [`OSC52_LARGE_PAYLOAD_BYTES`].
    pub(crate) exceeds_limit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClipboardContent {
    Image {
        /// MIME media type inferred from magic bytes.
        media_type: String,
        bytes: Vec<u8>,
    },
    Text(String),
}

/// Checks `SSH_CONNECTION` only, which `tmux` forwards into attached sessions, to gate host-local
/// clipboard tools.
#[must_use]
pub(crate) fn is_ssh_session() -> bool {
    let ssh_connection = env::var("SSH_CONNECTION").ok();
    is_ssh_session_from(ssh_connection.as_deref())
}

#[must_use]
fn is_ssh_session_from(ssh_connection: Option<&str>) -> bool {
    ssh_connection.is_some_and(|val| !val.trim().is_empty())
}

/// Checks `SSH_CONNECTION`, `SSH_CLIENT`, and `SSH_TTY`. Intended for UX hints rather than gating
/// local clipboard tools.
#[must_use]
pub(crate) fn is_remote_session() -> bool {
    let ssh_connection = env::var("SSH_CONNECTION").ok();
    let ssh_client = env::var("SSH_CLIENT").ok();
    let ssh_tty = env::var("SSH_TTY").ok();
    is_remote_session_from(
        ssh_connection.as_deref(),
        ssh_client.as_deref(),
        ssh_tty.as_deref(),
    )
}

#[must_use]
fn is_remote_session_from(
    ssh_connection: Option<&str>,
    ssh_client: Option<&str>,
    ssh_tty: Option<&str>,
) -> bool {
    [ssh_connection, ssh_client, ssh_tty]
        .into_iter()
        .any(|var| var.is_some_and(|val| !val.trim().is_empty()))
}

#[must_use]
pub(crate) fn detect_multiplexer() -> TerminalMultiplexer {
    let tmux = env::var("TMUX").ok();
    let sty = env::var("STY").ok();
    detect_multiplexer_from(tmux.as_deref(), sty.as_deref())
}

#[must_use]
fn detect_multiplexer_from(tmux: Option<&str>, sty: Option<&str>) -> TerminalMultiplexer {
    if tmux.is_some_and(|val| !val.is_empty()) {
        return TerminalMultiplexer::Tmux;
    }
    if sty.is_some_and(|val| !val.is_empty()) {
        return TerminalMultiplexer::Screen;
    }
    TerminalMultiplexer::None
}

#[must_use]
pub(crate) fn format_osc52(text: &str) -> String {
    format_osc52_for(text, detect_multiplexer())
}

// Inside `tmux` (including under iTerm2), wrap OSC 52 in DCS with a BEL (`\x07`) inner terminator
// and ST (`\x1b\\`) outer terminator to avoid doubled-ST parser issues in iTerm2.
#[must_use]
fn format_osc52_for(text: &str, multiplexer: TerminalMultiplexer) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    match multiplexer {
        TerminalMultiplexer::None => format!("\x1b]52;c;{encoded}\x07"),
        TerminalMultiplexer::Tmux => {
            format!(concat!("\x1bP", "tmux;\x1b\x1b]52;c;{}\x07\x1b\\"), encoded)
        }
        TerminalMultiplexer::Screen => format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\"),
    }
}

pub(crate) fn copy_to_clipboard<W: Write>(writer: &mut W, text: &str) -> io::Result<CopySummary> {
    let sequence = format_osc52(text);
    writer.write_all(sequence.as_bytes())?;
    writer.flush()?;

    let (lines, bytes) = crate::transcript::text_line_and_byte_counts(text);

    Ok(CopySummary {
        lines,
        bytes,
        exceeds_limit: bytes > OSC52_LARGE_PAYLOAD_BYTES,
    })
}

pub(crate) fn write_local_clipboard(text: &str) {
    #[cfg(target_os = "macos")]
    {
        macos::write(text);
    }

    #[cfg(not(target_os = "macos"))]
    {
        unix::write(text);
    }
}

/// Errors in SSH sessions. Otherwise delegates to [`read_local_clipboard`].
pub(crate) fn read_clipboard() -> Result<ClipboardContent> {
    read_clipboard_with(is_ssh_session(), read_local_clipboard)
}

fn read_clipboard_with(
    is_ssh: bool,
    local_reader: impl FnOnce() -> Result<ClipboardContent>,
) -> Result<ClipboardContent> {
    if is_ssh {
        bail!(
            "clipboard paste is unavailable in SSH sessions. Paste text directly through your \
             terminal, pass an image file path, or paste a `data:image/...;base64,...` URI"
        );
    }

    local_reader()
}

pub(crate) fn read_local_clipboard() -> Result<ClipboardContent> {
    #[cfg(target_os = "macos")]
    {
        macos::read()
    }

    #[cfg(not(target_os = "macos"))]
    {
        unix::read()
    }
}

fn decode_clipboard_image(declared_mime: &str, bytes: Vec<u8>) -> Result<ClipboardContent> {
    let sniffed = infer_media_type(None, &bytes);
    if !SUPPORTED_IMAGE_MIMES.contains(&sniffed.as_str()) {
        bail!("clipboard image payload has unrecognized magic bytes (declared {declared_mime})");
    }
    Ok(ClipboardContent::Image {
        media_type: sniffed,
        bytes,
    })
}

fn run_cli_stdin(program: &str, args: &[&str], input: &[u8]) -> bool {
    run_cli_stdin_with_timeout(program, args, input, CLI_TIMEOUT)
}

// Redirect stdout and stderr to null so `xclip` and `wl-copy` background clipboard holders exit
// their parent process immediately without hanging on inherited pipes.
fn run_cli_stdin_with_timeout(
    program: &str,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let stdin = child.stdin.take();
    thread::scope(|scope| {
        let write_handle = stdin.map(|mut pipe| scope.spawn(move || pipe.write_all(input).is_ok()));
        let wait_ok = wait_child_with_timeout(&mut child, program, timeout)
            .is_ok_and(|status| status.success());
        let write_ok = write_handle.is_none_or(|handle| handle.join().unwrap_or(false));
        wait_ok && write_ok
    })
}

fn run_cli_capture(program: &str, args: &[&str]) -> io::Result<(bool, Vec<u8>)> {
    run_cli_capture_with_timeout(program, args, CLI_TIMEOUT)
}

fn run_cli_capture_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<(bool, Vec<u8>)> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let status_res = wait_child_with_timeout(&mut child, program, timeout);
    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let status = status_res?;
    Ok((status.success(), stdout))
}

fn wait_child_with_timeout(
    child: &mut Child,
    program: &str,
    timeout: Duration,
) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    _ = child.kill();
                    _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("`{program}` timed out"),
                    ));
                }
                thread::sleep(
                    deadline
                        .saturating_duration_since(now)
                        .min(CLI_POLL_INTERVAL),
                );
            }
            Err(err) => {
                _ = child.kill();
                _ = child.wait();
                return Err(err);
            }
        }
    }
}

#[cfg(test)]
mod tests;
