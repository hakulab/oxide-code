//! Clipboard copy (OSC 52) and SSH-aware clipboard read (local OS tools and `OX_CLIPBOARD_SOCK`).

use std::env;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use ox_core::attachments::infer_media_type;

/// Environment variable pointing to a forwarded Unix domain socket serving `ox clip-serve`.
pub const CLIPBOARD_SOCK_ENV: &str = "OX_CLIPBOARD_SOCK";

/// Raw payload size threshold (75 KiB) above which some terminals truncate OSC 52 writes.
pub const OSC52_LARGE_PAYLOAD_BYTES: usize = 75 * 1024;

/// Maximum payload size accepted over `OX_CLIPBOARD_SOCK` regardless of caller limit (64 MiB).
pub const MAX_CLIPBOARD_SOCKET_BYTES: usize = 64 * 1024 * 1024;

/// Terminal multiplexer wrapping mode for OSC 52 passthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMultiplexer {
    /// Direct terminal output with no multiplexer wrapper.
    None,
    /// Running inside `tmux` (`$TMUX` is set).
    Tmux,
    /// Running inside GNU `screen` (`$STY` is set).
    Screen,
}

/// Summary of an OSC 52 clipboard write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopySummary {
    /// Number of lines in the copied text.
    pub lines: usize,
    /// Byte length of the copied text.
    pub bytes: usize,
    /// Whether the raw payload exceeds [`OSC52_LARGE_PAYLOAD_BYTES`].
    pub exceeds_limit: bool,
}

/// Content read from a local OS clipboard or an `OX_CLIPBOARD_SOCK` bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    /// Validated image payload with its MIME media type (for example `image/png`).
    Image {
        /// MIME media type inferred from magic bytes.
        media_type: String,
        /// Raw image bytes.
        bytes: Vec<u8>,
    },
    /// UTF-8 plain text.
    Text(String),
}

/// JSON header line sent by `ox clip-serve` in response to `GET\n`.
#[derive(Debug, Serialize, Deserialize)]
struct ClipboardSocketHeader {
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    len: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Returns `true` when `SSH_CONNECTION` is set and non-empty.
///
/// Checking `SSH_CONNECTION` gates host-local clipboard tools inside `tmux`, where
/// `SSH_CONNECTION` is forwarded into attached sessions.
#[must_use]
pub fn is_ssh_session() -> bool {
    let ssh_connection = env::var("SSH_CONNECTION").ok();
    is_ssh_session_from(ssh_connection.as_deref())
}

/// Pure helper backing [`is_ssh_session`].
#[must_use]
pub fn is_ssh_session_from(ssh_connection: Option<&str>) -> bool {
    ssh_connection.is_some_and(|val| !val.trim().is_empty())
}

/// Returns `true` when any of `SSH_CONNECTION`, `SSH_CLIENT`, or `SSH_TTY` is set and non-empty.
///
/// Intended for UX hints (such as warning that a dragged file path looks local to the workstation).
#[must_use]
pub fn is_remote_session() -> bool {
    let ssh_connection = env::var("SSH_CONNECTION").ok();
    let ssh_client = env::var("SSH_CLIENT").ok();
    let ssh_tty = env::var("SSH_TTY").ok();
    is_remote_session_from(
        ssh_connection.as_deref(),
        ssh_client.as_deref(),
        ssh_tty.as_deref(),
    )
}

/// Pure helper backing [`is_remote_session`].
#[must_use]
pub fn is_remote_session_from(
    ssh_connection: Option<&str>,
    ssh_client: Option<&str>,
    ssh_tty: Option<&str>,
) -> bool {
    [ssh_connection, ssh_client, ssh_tty]
        .into_iter()
        .any(|var| var.is_some_and(|val| !val.trim().is_empty()))
}

/// Detects the active terminal multiplexer from the process environment.
#[must_use]
pub fn detect_multiplexer() -> TerminalMultiplexer {
    let tmux = env::var("TMUX").ok();
    let sty = env::var("STY").ok();
    detect_multiplexer_from(tmux.as_deref(), sty.as_deref())
}

/// Detects the active terminal multiplexer from explicit `TMUX` and `STY` values.
#[must_use]
pub fn detect_multiplexer_from(tmux: Option<&str>, sty: Option<&str>) -> TerminalMultiplexer {
    if tmux.is_some_and(|val| !val.is_empty()) {
        return TerminalMultiplexer::Tmux;
    }
    if sty.is_some_and(|val| !val.is_empty()) {
        return TerminalMultiplexer::Screen;
    }
    TerminalMultiplexer::None
}

/// Encodes `text` as an OSC 52 escape sequence for the current terminal environment.
#[must_use]
pub fn format_osc52(text: &str) -> String {
    format_osc52_for(text, detect_multiplexer())
}

/// Encodes `text` as an OSC 52 escape sequence for the given `multiplexer`.
///
/// Inside `tmux` (including when `LC_TERMINAL == "iTerm2"`), this uses DCS-wrapped OSC 52 with a
/// BEL (`\x07`) inner terminator and ST (`\x1b\\`) outer terminator, which avoids doubled-ST
/// parser issues in iTerm2.
#[must_use]
pub fn format_osc52_for(text: &str, multiplexer: TerminalMultiplexer) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    match multiplexer {
        TerminalMultiplexer::None => format!("\x1b]52;c;{encoded}\x07"),
        TerminalMultiplexer::Tmux => {
            format!(concat!("\x1bP", "tmux;\x1b\x1b]52;c;{}\x07\x1b\\"), encoded)
        }
        TerminalMultiplexer::Screen => format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\"),
    }
}

/// Writes an OSC 52 clipboard sequence for `text` to `writer` and flushes it.
pub fn copy_to_clipboard<W: Write>(writer: &mut W, text: &str) -> io::Result<CopySummary> {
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

/// Encodes an `ox clip-serve` protocol response (1-line JSON header + exact raw payload bytes).
pub fn write_clipboard_socket_response<W: Write>(
    writer: &mut W,
    result: std::result::Result<&ClipboardContent, &str>,
) -> io::Result<()> {
    match result {
        Ok(ClipboardContent::Image { media_type, bytes }) => {
            let header = ClipboardSocketHeader {
                mime: Some(media_type.clone()),
                len: Some(bytes.len()),
                error: None,
            };
            let line = serde_json::to_string(&header)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.write_all(bytes)?;
            writer.flush()
        }

        Ok(ClipboardContent::Text(text)) => {
            let bytes = text.as_bytes();
            let header = ClipboardSocketHeader {
                mime: Some("text/plain".to_owned()),
                len: Some(bytes.len()),
                error: None,
            };
            let line = serde_json::to_string(&header)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.write_all(bytes)?;
            writer.flush()
        }

        Err(message) => {
            let header = ClipboardSocketHeader {
                mime: None,
                len: None,
                error: Some(message.to_owned()),
            };
            let line = serde_json::to_string(&header)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()
        }
    }
}

/// Reads clipboard content from `OX_CLIPBOARD_SOCK` (when set) or local OS clipboard tools (when
/// not in an SSH session).
pub fn read_clipboard(max_bytes: usize) -> Result<ClipboardContent> {
    if let Ok(sock) = env::var(CLIPBOARD_SOCK_ENV)
        && !sock.trim().is_empty()
    {
        return read_clipboard_from_socket(Path::new(sock.trim()), max_bytes);
    }

    if is_ssh_session() {
        bail!(
            "local clipboard read is disabled in SSH sessions. Forward your workstation \
             clipboard with `ox clip-serve` and `OX_CLIPBOARD_SOCK`, or paste a \
             `data:image/...;base64,...` URI"
        );
    }

    read_local_clipboard()
}

/// Reads clipboard content from an `ox clip-serve` Unix domain socket.
#[cfg(unix)]
pub fn read_clipboard_from_socket(path: &Path, max_bytes: usize) -> Result<ClipboardContent> {
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    const MAX_HEADER_LINE_BYTES: u64 = 4096;

    let mut stream = UnixStream::connect(path)
        .with_context(|| format!("failed to connect to clipboard socket {}", path.display()))?;
    let timeout = Duration::from_secs(5);
    _ = stream.set_read_timeout(Some(timeout));
    _ = stream.set_write_timeout(Some(timeout));

    stream
        .write_all(b"GET\n")
        .context("failed to send GET to clipboard socket")?;
    stream
        .flush()
        .context("failed to flush clipboard socket request")?;

    let mut reader = BufReader::new(stream);
    let mut header_line = String::new();
    let read = reader
        .by_ref()
        .take(MAX_HEADER_LINE_BYTES)
        .read_line(&mut header_line)
        .context("failed to read clipboard socket header")?;
    if read == 0 {
        bail!("clipboard socket closed before sending a response");
    }
    if !header_line.ends_with('\n') {
        bail!("clipboard socket header exceeded {MAX_HEADER_LINE_BYTES} bytes or was truncated");
    }

    let header: ClipboardSocketHeader = serde_json::from_str(header_line.trim())
        .context("invalid JSON header from clipboard socket")?;
    if let Some(err) = header.error {
        bail!("{err}");
    }

    let mime = header
        .mime
        .ok_or_else(|| anyhow::anyhow!("clipboard socket header missing `mime` field"))?;
    let len = header
        .len
        .ok_or_else(|| anyhow::anyhow!("clipboard socket header missing `len` field"))?;

    let effective_limit = max_bytes.min(MAX_CLIPBOARD_SOCKET_BYTES);
    if len > effective_limit {
        bail!("clipboard payload ({len} bytes) exceeds max size ({effective_limit} bytes)");
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .context("failed to read clipboard payload bytes")?;

    decode_clipboard_payload(&mime, payload)
}

/// Reads clipboard content from an `ox clip-serve` Unix domain socket.
#[cfg(not(unix))]
pub fn read_clipboard_from_socket(_path: &Path, _max_bytes: usize) -> Result<ClipboardContent> {
    bail!("`OX_CLIPBOARD_SOCK` Unix sockets are only supported on Unix platforms")
}

fn decode_clipboard_payload(mime: &str, bytes: Vec<u8>) -> Result<ClipboardContent> {
    let base_mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base_mime.starts_with("image/") {
        let sniffed = infer_media_type(None, &bytes);
        if !matches!(
            sniffed.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        ) {
            bail!("clipboard image payload has unrecognized magic bytes (declared {base_mime})");
        }
        return Ok(ClipboardContent::Image {
            media_type: sniffed,
            bytes,
        });
    }

    if base_mime.starts_with("text/") {
        let text = String::from_utf8(bytes).context("clipboard text payload is not valid UTF-8")?;
        return Ok(ClipboardContent::Text(text));
    }

    bail!("unsupported clipboard MIME type `{mime}`")
}

/// Reads an image or plain text from the host OS clipboard using standard OS CLI tools.
pub fn read_local_clipboard() -> Result<ClipboardContent> {
    #[cfg(target_os = "macos")]
    {
        read_macos_clipboard()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        read_unix_clipboard()
    }

    #[cfg(windows)]
    {
        read_windows_clipboard()
    }

    #[cfg(not(any(unix, windows)))]
    {
        bail!("local OS clipboard reading is not supported on this platform")
    }
}

#[cfg(target_os = "macos")]
fn read_macos_clipboard() -> Result<ClipboardContent> {
    use std::process::Command;

    if let Some(image) = read_macos_clipboard_image()? {
        return Ok(image);
    }

    let output = Command::new("pbpaste")
        .output()
        .context("failed to invoke `pbpaste`")?;
    if !output.status.success() {
        bail!("`pbpaste` exited with status {}", output.status);
    }
    let text = String::from_utf8(output.stdout).context("`pbpaste` output is not valid UTF-8")?;
    if text.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(ClipboardContent::Text(text))
}

#[cfg(target_os = "macos")]
fn read_macos_clipboard_image() -> Result<Option<ClipboardContent>> {
    use std::process::Command;

    let tmp = tempfile::NamedTempFile::new().context("failed to create temp clipboard file")?;
    let tmp_path = tmp.path().to_string_lossy().into_owned();

    let script = concat!(
        "on run argv\n",
        "  set outPath to item 1 of argv\n",
        "  try\n",
        "    set imgData to the clipboard as «class PNGf»\n",
        "    set f to open for access POSIX file outPath with write permission\n",
        "    try\n",
        "      set eof f to 0\n",
        "      write imgData to f\n",
        "      close access f\n",
        "      return \"image/png\"\n",
        "    on error\n",
        "      try\n",
        "        close access f\n",
        "      end try\n",
        "    end try\n",
        "  end try\n",
        "  try\n",
        "    set imgData to the clipboard as JPEG picture\n",
        "    set f to open for access POSIX file outPath with write permission\n",
        "    try\n",
        "      set eof f to 0\n",
        "      write imgData to f\n",
        "      close access f\n",
        "      return \"image/jpeg\"\n",
        "    on error\n",
        "      try\n",
        "        close access f\n",
        "      end try\n",
        "    end try\n",
        "  end try\n",
        "  return \"\"\n",
        "end run\n",
    );

    let Ok(output) = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .arg("--")
        .arg(&tmp_path)
        .output()
    else {
        return Ok(None);
    };

    if !output.status.success() {
        return Ok(None);
    }

    let declared = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if declared.is_empty() {
        return Ok(None);
    }

    let bytes = std::fs::read(tmp.path()).context("failed to read clipboard image temp file")?;
    if bytes.is_empty() {
        return Ok(None);
    }

    Ok(Some(decode_clipboard_payload(&declared, bytes)?))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_unix_clipboard() -> Result<ClipboardContent> {
    if env::var("WAYLAND_DISPLAY").is_ok_and(|val| !val.trim().is_empty())
        && let Some(content) = read_wayland_clipboard()?
    {
        return Ok(content);
    }

    if env::var("DISPLAY").is_ok_and(|val| !val.trim().is_empty())
        && let Some(content) = read_x11_clipboard()?
    {
        return Ok(content);
    }

    if (env::var("WSL_DISTRO_NAME").is_ok_and(|val| !val.trim().is_empty())
        || env::var("WSL_INTEROP").is_ok_and(|val| !val.trim().is_empty()))
        && let Ok(content) = read_powershell_clipboard()
    {
        return Ok(content);
    }

    bail!("no supported clipboard tool available (install `wl-paste` on Wayland or `xclip` on X11)")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn pick_preferred_image_mime(targets_output: &str) -> Option<&'static str> {
    const PREFERRED: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
    for &candidate in PREFERRED {
        if targets_output.lines().any(|line| line.trim() == candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_wayland_clipboard() -> Result<Option<ClipboardContent>> {
    use std::process::Command;

    let Ok(types_out) = Command::new("wl-paste").arg("--list-types").output() else {
        return Ok(None);
    };
    if !types_out.status.success() {
        return Ok(None);
    }

    let types = String::from_utf8_lossy(&types_out.stdout);
    if let Some(mime) = pick_preferred_image_mime(&types) {
        let img_out = Command::new("wl-paste")
            .args(["--no-newline", "--type", mime])
            .output()
            .context("failed to invoke `wl-paste` for image")?;
        if img_out.status.success() && !img_out.stdout.is_empty() {
            return Ok(Some(decode_clipboard_payload(mime, img_out.stdout)?));
        }
    }

    let text_out = Command::new("wl-paste")
        .arg("--no-newline")
        .output()
        .context("failed to invoke `wl-paste`")?;
    if text_out.status.success() && !text_out.stdout.is_empty() {
        let text =
            String::from_utf8(text_out.stdout).context("`wl-paste` output is not valid UTF-8")?;
        return Ok(Some(ClipboardContent::Text(text)));
    }

    bail!("Wayland clipboard is empty")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_x11_clipboard() -> Result<Option<ClipboardContent>> {
    use std::process::Command;

    let Ok(targets_out) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .output()
    else {
        return Ok(None);
    };
    if !targets_out.status.success() {
        return Ok(None);
    }

    let targets = String::from_utf8_lossy(&targets_out.stdout);
    if let Some(mime) = pick_preferred_image_mime(&targets) {
        let img_out = Command::new("xclip")
            .args(["-selection", "clipboard", "-t", mime, "-o"])
            .output()
            .context("failed to invoke `xclip` for image")?;
        if img_out.status.success() && !img_out.stdout.is_empty() {
            return Ok(Some(decode_clipboard_payload(mime, img_out.stdout)?));
        }
    }

    let text_out = Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .output()
        .context("failed to invoke `xclip`")?;
    if text_out.status.success() && !text_out.stdout.is_empty() {
        let text =
            String::from_utf8(text_out.stdout).context("`xclip` output is not valid UTF-8")?;
        return Ok(Some(ClipboardContent::Text(text)));
    }

    bail!("X11 clipboard is empty")
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn read_powershell_clipboard() -> Result<ClipboardContent> {
    use std::process::Command;

    let img_script = "Add-Type -AssemblyName System.Windows.Forms; \
        $img = [System.Windows.Forms.Clipboard]::GetImage(); \
        if ($img -ne $null) { \
            $ms = New-Object System.IO.MemoryStream; \
            $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
            [Convert]::ToBase64String($ms.ToArray()) \
        }";
    if let Ok(img_out) = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", img_script])
        .output()
        && img_out.status.success()
    {
        let b64: String = String::from_utf8_lossy(&img_out.stdout)
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !b64.is_empty() {
            let bytes = STANDARD
                .decode(&b64)
                .context("invalid base64 image from powershell.exe")?;
            return decode_clipboard_payload("image/png", bytes);
        }
    }

    let text_out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Clipboard -Raw",
        ])
        .output()
        .context("failed to invoke `powershell.exe`")?;
    if !text_out.status.success() {
        bail!("`powershell.exe` exited with status {}", text_out.status);
    }
    let text = String::from_utf8(text_out.stdout)
        .context("`powershell.exe` clipboard output is not valid UTF-8")?;
    let trimmed = text.trim_end_matches(['\r', '\n']).to_owned();
    if trimmed.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(ClipboardContent::Text(trimmed))
}

#[cfg(windows)]
fn read_windows_clipboard() -> Result<ClipboardContent> {
    read_powershell_clipboard()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_and_remote_session_detection() {
        assert!(!is_ssh_session_from(None));
        assert!(!is_ssh_session_from(Some("")));
        assert!(!is_ssh_session_from(Some("   ")));
        assert!(is_ssh_session_from(Some("10.0.0.2 54321 10.0.0.1 22")));

        assert!(!is_remote_session_from(None, None, None));
        assert!(!is_remote_session_from(Some(""), Some(" "), None));
        assert!(is_remote_session_from(
            Some("10.0.0.2 54321 10.0.0.1 22"),
            None,
            None
        ));
        assert!(is_remote_session_from(
            None,
            Some("10.0.0.2 54321 22"),
            None
        ));
        assert!(is_remote_session_from(None, None, Some("/dev/pts/3")));
    }

    #[test]
    fn detect_multiplexer_handles_plain_tmux_and_screen() {
        assert_eq!(
            detect_multiplexer_from(None, None),
            TerminalMultiplexer::None
        );
        assert_eq!(
            detect_multiplexer_from(Some(""), Some("")),
            TerminalMultiplexer::None
        );
        assert_eq!(
            detect_multiplexer_from(
                Some("/tmp/tmux-1000/default,123,0"),
                Some("1234.pts-0.host")
            ),
            TerminalMultiplexer::Tmux
        );
        assert_eq!(
            detect_multiplexer_from(Some(""), Some("1234.pts-0.host")),
            TerminalMultiplexer::Screen
        );
        assert_eq!(
            detect_multiplexer_from(None, Some("1234.pts-0.host")),
            TerminalMultiplexer::Screen
        );
    }

    #[test]
    fn format_osc52_plain() {
        let seq = format_osc52_for("hello", TerminalMultiplexer::None);
        assert_eq!(seq, "\x1b]52;c;aGVsbG8=\x07");
    }

    #[test]
    fn format_osc52_tmux_passthrough_uses_bel_inner_terminator() {
        let seq = format_osc52_for("hello", TerminalMultiplexer::Tmux);
        assert_eq!(
            seq,
            concat!("\x1bP", "tmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\")
        );
        // Must not contain doubled ST (`\x1b\x1b\\`) which crashes iTerm2 inside tmux.
        assert!(!seq.contains("\x1b\x1b\\"));
    }

    #[test]
    fn format_osc52_screen_passthrough() {
        let seq = format_osc52_for("hello", TerminalMultiplexer::Screen);
        assert_eq!(seq, "\x1bP\x1b]52;c;aGVsbG8=\x07\x1b\\");
    }

    #[test]
    fn copy_to_clipboard_writes_and_summarizes() {
        let mut buf = Vec::new();
        let text = "line 1\nline 2";
        let summary = copy_to_clipboard(&mut buf, text).expect("write to vec");
        assert_eq!(summary.lines, 2);
        assert_eq!(summary.bytes, 13);
        assert!(!summary.exceeds_limit);
        let written = String::from_utf8(buf).expect("valid utf8");
        let expected_encoded = STANDARD.encode(text.as_bytes());
        assert!(written.contains(&format!("]52;c;{expected_encoded}\x07")));
    }

    #[test]
    fn copy_to_clipboard_flags_large_payload() {
        let mut buf = Vec::new();
        let payload = "a".repeat(OSC52_LARGE_PAYLOAD_BYTES + 1);
        let summary = copy_to_clipboard(&mut buf, &payload).expect("write to vec");
        assert_eq!(summary.lines, 1);
        assert_eq!(summary.bytes, OSC52_LARGE_PAYLOAD_BYTES + 1);
        assert!(summary.exceeds_limit);
    }

    #[test]
    fn copy_to_clipboard_handles_empty_input() {
        assert_eq!(
            format_osc52_for("", TerminalMultiplexer::None),
            "\x1b]52;c;\x07"
        );
        let mut buf = Vec::new();
        let summary = copy_to_clipboard(&mut buf, "").expect("write to vec");
        assert_eq!(
            summary,
            CopySummary {
                lines: 0,
                bytes: 0,
                exceeds_limit: false,
            }
        );
        let written = String::from_utf8(buf).expect("valid utf8");
        assert!(written.contains("]52;c;\x07"));
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_socket_round_trip_image_text_and_errors() {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("ox-clip.sock");
        let listener = UnixListener::bind(&sock).expect("bind unix socket");

        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-body".to_vec();
        let expected_png = png_bytes.clone();

        let server = std::thread::spawn(move || {
            let responses = [
                Ok(ClipboardContent::Image {
                    media_type: "image/png".into(),
                    bytes: png_bytes,
                }),
                Ok(ClipboardContent::Text("hello from workstation".into())),
                Err("clipboard is empty".to_owned()),
            ];

            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read GET");
                assert_eq!(line, "GET\n");
                match &response {
                    Ok(content) => {
                        write_clipboard_socket_response(&mut stream, Ok(content))
                            .expect("write content");
                    }
                    Err(msg) => {
                        write_clipboard_socket_response(&mut stream, Err(msg.as_str()))
                            .expect("write error");
                    }
                }
            }
        });

        let img = read_clipboard_from_socket(&sock, 1024 * 1024).expect("read image");
        assert_eq!(
            img,
            ClipboardContent::Image {
                media_type: "image/png".into(),
                bytes: expected_png,
            }
        );

        let txt = read_clipboard_from_socket(&sock, 1024 * 1024).expect("read text");
        assert_eq!(txt, ClipboardContent::Text("hello from workstation".into()));

        let err = read_clipboard_from_socket(&sock, 1024 * 1024).expect_err("server error");
        assert!(err.to_string().contains("clipboard is empty"));

        server.join().expect("server thread");
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_socket_rejects_oversized_mismatched_magic_and_unsupported_mime() {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("ox-clip-edge.sock");
        let listener = UnixListener::bind(&sock).expect("bind unix socket");

        let server = std::thread::spawn(move || {
            let raw_responses: [&[u8]; 3] = [
                b"{\"mime\":\"image/png\",\"len\":99999}\n",
                b"{\"mime\":\"image/png\",\"len\":5}\nhello",
                b"{\"mime\":\"application/octet-stream\",\"len\":3}\nabc",
            ];

            for raw in raw_responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read GET");
                stream.write_all(raw).expect("write raw response");
                stream.flush().expect("flush raw response");
            }
        });

        let err = read_clipboard_from_socket(&sock, 64).expect_err("oversized len");
        assert!(err.to_string().contains("exceeds max size"));

        let err = read_clipboard_from_socket(&sock, 1024).expect_err("mismatched magic");
        assert!(err.to_string().contains("unrecognized magic bytes"));

        let err = read_clipboard_from_socket(&sock, 1024).expect_err("unsupported mime");
        assert!(err.to_string().contains("unsupported clipboard MIME type"));

        server.join().expect("server thread");
    }
}
