//! Clipboard copy (OSC 52) and SSH-aware local OS clipboard read.

use std::env;
use std::io::{self, Write};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ox_core::attachments::infer_media_type;

/// Raw payload size threshold (75 KiB) above which some terminals truncate OSC 52 writes.
pub const OSC52_LARGE_PAYLOAD_BYTES: usize = 75 * 1024;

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

/// Content read from the local OS clipboard.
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

/// Reads clipboard content from local OS clipboard tools when not in an SSH session.
pub fn read_clipboard() -> Result<ClipboardContent> {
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

fn decode_clipboard_image(declared_mime: &str, bytes: Vec<u8>) -> Result<ClipboardContent> {
    let sniffed = infer_media_type(None, &bytes);
    if !matches!(
        sniffed.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        bail!("clipboard image payload has unrecognized magic bytes (declared {declared_mime})");
    }
    Ok(ClipboardContent::Image {
        media_type: sniffed,
        bytes,
    })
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

    Ok(Some(decode_clipboard_image(&declared, bytes)?))
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn run_cli_capture(program: &str, args: &[&str]) -> io::Result<(bool, Vec<u8>)> {
    let output = Command::new(program).args(args).output()?;
    Ok((output.status.success(), output.stdout))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn read_unix_clipboard() -> Result<ClipboardContent> {
    let wayland = env::var("WAYLAND_DISPLAY").ok();
    let display = env::var("DISPLAY").ok();
    let wsl_distro = env::var("WSL_DISTRO_NAME").ok();
    let wsl_interop = env::var("WSL_INTEROP").ok();
    read_unix_clipboard_with(
        wayland.as_deref(),
        display.as_deref(),
        wsl_distro.as_deref(),
        wsl_interop.as_deref(),
        &mut run_cli_capture,
    )
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn read_unix_clipboard_with(
    wayland: Option<&str>,
    display: Option<&str>,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<ClipboardContent> {
    if wayland.is_some_and(|val| !val.trim().is_empty())
        && let Some(content) = read_wayland_clipboard_with(run)?
    {
        return Ok(content);
    }

    if display.is_some_and(|val| !val.trim().is_empty())
        && let Some(content) = read_x11_clipboard_with(run)?
    {
        return Ok(content);
    }

    if (wsl_distro.is_some_and(|val| !val.trim().is_empty())
        || wsl_interop.is_some_and(|val| !val.trim().is_empty()))
        && let Ok(content) = read_powershell_clipboard_with(run)
    {
        return Ok(content);
    }

    bail!("no supported clipboard tool available (install `wl-paste` on Wayland or `xclip` on X11)")
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn pick_preferred_image_mime(targets_output: &str) -> Option<&'static str> {
    const PREFERRED: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
    PREFERRED
        .iter()
        .copied()
        .find(|&candidate| targets_output.lines().any(|line| line.trim() == candidate))
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn read_wayland_clipboard_with(
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<ClipboardContent>> {
    let Ok((true, types_bytes)) = run("wl-paste", &["--list-types"]) else {
        return Ok(None);
    };

    let types = String::from_utf8_lossy(&types_bytes);
    if let Some(mime) = pick_preferred_image_mime(&types) {
        let (ok, stdout) = run("wl-paste", &["--no-newline", "--type", mime])
            .context("failed to invoke `wl-paste` for image")?;
        if ok && !stdout.is_empty() {
            return Ok(Some(decode_clipboard_image(mime, stdout)?));
        }
    }

    let (ok, stdout) = run("wl-paste", &["--no-newline"]).context("failed to invoke `wl-paste`")?;
    if ok && !stdout.is_empty() {
        let text = String::from_utf8(stdout).context("`wl-paste` output is not valid UTF-8")?;
        return Ok(Some(ClipboardContent::Text(text)));
    }

    bail!("Wayland clipboard is empty")
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn read_x11_clipboard_with(
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<ClipboardContent>> {
    let Ok((true, targets_bytes)) =
        run("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
    else {
        return Ok(None);
    };

    let targets = String::from_utf8_lossy(&targets_bytes);
    if let Some(mime) = pick_preferred_image_mime(&targets) {
        let (ok, stdout) = run("xclip", &["-selection", "clipboard", "-t", mime, "-o"])
            .context("failed to invoke `xclip` for image")?;
        if ok && !stdout.is_empty() {
            return Ok(Some(decode_clipboard_image(mime, stdout)?));
        }
    }

    let (ok, stdout) =
        run("xclip", &["-selection", "clipboard", "-o"]).context("failed to invoke `xclip`")?;
    if ok && !stdout.is_empty() {
        let text = String::from_utf8(stdout).context("`xclip` output is not valid UTF-8")?;
        return Ok(Some(ClipboardContent::Text(text)));
    }

    bail!("X11 clipboard is empty")
}

#[cfg(any(test, windows, all(unix, not(target_os = "macos"))))]
fn read_powershell_clipboard_with(
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<ClipboardContent> {
    let img_script = "Add-Type -AssemblyName System.Windows.Forms; \
        $img = [System.Windows.Forms.Clipboard]::GetImage(); \
        if ($img -ne $null) { \
            $ms = New-Object System.IO.MemoryStream; \
            $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
            [Convert]::ToBase64String($ms.ToArray()) \
        }";
    if let Ok((true, stdout)) = run(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", img_script],
    ) {
        let b64: String = String::from_utf8_lossy(&stdout)
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !b64.is_empty() {
            let bytes = STANDARD
                .decode(&b64)
                .context("invalid base64 image from powershell.exe")?;
            return decode_clipboard_image("image/png", bytes);
        }
    }

    let (ok, stdout) = run(
        "powershell.exe",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Clipboard -Raw",
        ],
    )
    .context("failed to invoke `powershell.exe`")?;
    if !ok {
        bail!("`powershell.exe` exited with non-zero status");
    }
    let text = String::from_utf8(stdout)
        .context("`powershell.exe` clipboard output is not valid UTF-8")?;
    let trimmed = text.trim_end_matches(['\r', '\n']).to_owned();
    if trimmed.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(ClipboardContent::Text(trimmed))
}

#[cfg(windows)]
fn read_windows_clipboard() -> Result<ClipboardContent> {
    read_powershell_clipboard_with(&mut run_cli_capture)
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

    #[test]
    fn read_clipboard_with_dispatches_ssh_and_local() {
        let local = read_clipboard_with(false, || Ok(ClipboardContent::Text("local".into())))
            .expect("local read");
        assert_eq!(local, ClipboardContent::Text("local".into()));

        let ssh_err =
            read_clipboard_with(true, || Ok(ClipboardContent::Text("unreachable".into())))
                .expect_err("ssh should fail");
        let msg = ssh_err.to_string();
        assert!(msg.contains("SSH"));
        assert!(msg.contains("data:image/...;base64,..."));
    }

    #[test]
    fn decode_clipboard_image_sniffs_valid_images_and_rejects_invalid_magic() {
        let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();
        assert_eq!(
            decode_clipboard_image("image/png", png.clone()).expect("valid png"),
            ClipboardContent::Image {
                media_type: "image/png".into(),
                bytes: png,
            }
        );

        let err = decode_clipboard_image("image/png", b"not-an-image".to_vec())
            .expect_err("invalid magic bytes must fail");
        assert!(err.to_string().contains("unrecognized magic bytes"));
    }

    #[test]
    fn pick_preferred_image_mime_orders_formats_and_ignores_non_images() {
        assert_eq!(
            pick_preferred_image_mime("text/plain\nimage/jpeg\nimage/png\n"),
            Some("image/png")
        );
        assert_eq!(
            pick_preferred_image_mime("text/plain\nimage/gif\nimage/webp\n"),
            Some("image/webp")
        );
        assert_eq!(pick_preferred_image_mime("text/plain\nUTF8_STRING\n"), None);
    }

    #[test]
    fn read_unix_clipboard_reads_wayland_image_and_text() {
        let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();

        let mut wayland_img = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            assert_eq!(prog, "wl-paste");
            match args {
                ["--list-types"] => Ok((true, b"text/plain\nimage/png\n".to_vec())),
                ["--no-newline", "--type", "image/png"] => Ok((true, png.clone())),
                _ => Ok((false, Vec::new())),
            }
        };
        assert_eq!(
            read_unix_clipboard_with(Some("wayland-0"), None, None, None, &mut wayland_img)
                .expect("wayland image"),
            ClipboardContent::Image {
                media_type: "image/png".into(),
                bytes: png,
            }
        );

        let mut wayland_txt = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            assert_eq!(prog, "wl-paste");
            match args {
                ["--list-types"] => Ok((true, b"text/plain\n".to_vec())),
                ["--no-newline"] => Ok((true, b"hello wayland".to_vec())),
                _ => Ok((false, Vec::new())),
            }
        };
        assert_eq!(
            read_unix_clipboard_with(Some("wayland-0"), None, None, None, &mut wayland_txt)
                .expect("wayland text"),
            ClipboardContent::Text("hello wayland".into())
        );
    }

    #[test]
    fn read_unix_clipboard_errors_on_empty_wayland_clipboard() {
        let mut wayland_empty = |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            match args {
                ["--list-types"] => Ok((true, b"text/plain\n".to_vec())),
                _ => Ok((true, Vec::new())),
            }
        };
        assert!(
            read_unix_clipboard_with(Some("wayland-0"), None, None, None, &mut wayland_empty)
                .expect_err("empty wayland")
                .to_string()
                .contains("Wayland clipboard is empty")
        );
    }

    #[test]
    fn read_unix_clipboard_reads_x11_image_and_text() {
        let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();

        let mut x11_img = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            assert_eq!(prog, "xclip");
            match args {
                ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                    Ok((true, b"UTF8_STRING\nimage/png\n".to_vec()))
                }
                ["-selection", "clipboard", "-t", "image/png", "-o"] => Ok((true, png.clone())),
                _ => Ok((false, Vec::new())),
            }
        };
        assert_eq!(
            read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_img)
                .expect("x11 image"),
            ClipboardContent::Image {
                media_type: "image/png".into(),
                bytes: png,
            }
        );

        let mut x11_txt = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            assert_eq!(prog, "xclip");
            match args {
                ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                    Ok((true, b"UTF8_STRING\n".to_vec()))
                }
                ["-selection", "clipboard", "-o"] => Ok((true, b"hello x11".to_vec())),
                _ => Ok((false, Vec::new())),
            }
        };
        assert_eq!(
            read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_txt).expect("x11 text"),
            ClipboardContent::Text("hello x11".into())
        );
    }

    #[test]
    fn read_unix_clipboard_errors_on_empty_x11_clipboard() {
        let mut x11_empty = |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            match args {
                ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                    Ok((true, b"UTF8_STRING\n".to_vec()))
                }
                _ => Ok((true, Vec::new())),
            }
        };
        assert!(
            read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_empty)
                .expect_err("empty x11")
                .to_string()
                .contains("X11 clipboard is empty")
        );
    }

    #[test]
    fn read_unix_clipboard_reads_wsl_powershell_image_and_text() {
        let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();
        let png_b64 = STANDARD.encode(&png);

        let mut wsl_img = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            assert_eq!(prog, "powershell.exe");
            if args.last().is_some_and(|cmd| cmd.contains("GetImage")) {
                Ok((true, png_b64.as_bytes().to_vec()))
            } else {
                Ok((false, Vec::new()))
            }
        };
        assert_eq!(
            read_unix_clipboard_with(None, None, Some("Ubuntu"), None, &mut wsl_img)
                .expect("wsl image"),
            ClipboardContent::Image {
                media_type: "image/png".into(),
                bytes: png,
            }
        );

        let mut wsl_txt = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            assert_eq!(prog, "powershell.exe");
            if args.last() == Some(&"Get-Clipboard -Raw") {
                Ok((true, b"hello wsl\r\n".to_vec()))
            } else {
                Ok((true, Vec::new()))
            }
        };
        assert_eq!(
            read_unix_clipboard_with(None, None, None, Some("/run/WSL/1"), &mut wsl_txt)
                .expect("wsl text"),
            ClipboardContent::Text("hello wsl".into())
        );
    }

    #[test]
    fn read_powershell_clipboard_errors_on_nonzero_exit_and_empty_output() {
        let mut wsl_fail = |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            Ok((false, Vec::new()))
        };
        assert!(
            read_powershell_clipboard_with(&mut wsl_fail)
                .expect_err("powershell non-zero")
                .to_string()
                .contains("non-zero")
        );

        let mut wsl_empty = |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            Ok((true, b"\r\n".to_vec()))
        };
        assert!(
            read_powershell_clipboard_with(&mut wsl_empty)
                .expect_err("powershell empty")
                .to_string()
                .contains("empty")
        );
    }

    #[test]
    fn read_unix_clipboard_errors_when_no_clipboard_tool_is_available() {
        let mut missing_tool = |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            Err(io::Error::new(io::ErrorKind::NotFound, "not found"))
        };
        assert!(
            read_unix_clipboard_with(
                Some("wayland-0"),
                Some(":0"),
                Some("Ubuntu"),
                None,
                &mut missing_tool,
            )
            .expect_err("no tools")
            .to_string()
            .contains("no supported clipboard tool")
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn run_cli_capture_captures_stdout_status_and_spawn_errors() {
        assert_eq!(
            run_cli_capture("printf", &["ok"]).expect("printf succeeds"),
            (true, b"ok".to_vec())
        );
        assert_eq!(
            run_cli_capture("false", &[]).expect("false runs"),
            (false, Vec::new())
        );
        assert!(run_cli_capture("ox-nonexistent-clipboard-cli", &[]).is_err());
    }
}
