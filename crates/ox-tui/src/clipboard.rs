//! Clipboard copy (OSC 52 + best-effort local OS write) and SSH-aware local OS clipboard read.

use std::env;
use std::io::{self, Write};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ox_core::attachments::infer_media_type;

/// Raw payload size threshold (75 KiB) above which some terminals truncate OSC 52 writes.
pub(crate) const OSC52_LARGE_PAYLOAD_BYTES: usize = 75 * 1024;

const SUPPORTED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

#[cfg(target_os = "macos")]
const MACOS_IMAGE_SCRIPT: &str = include_str!("clipboard/macos_image.applescript");

#[cfg(any(test, not(target_os = "macos")))]
const WSL_CLIPBOARD_IMAGE_SCRIPT: &str = include_str!("clipboard/wsl_clipboard.ps1");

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

#[cfg(test)]
pub(crate) fn copy_osc52<W: Write>(writer: &mut W, text: &str) -> io::Result<CopySummary> {
    copy_to_clipboard_with(writer, text, true, |_| {})
}

pub(crate) fn copy_to_clipboard<W: Write>(writer: &mut W, text: &str) -> io::Result<CopySummary> {
    copy_to_clipboard_with(writer, text, is_ssh_session(), write_local_clipboard)
}

fn copy_to_clipboard_with<W: Write>(
    writer: &mut W,
    text: &str,
    is_ssh: bool,
    local_writer: impl FnOnce(&str),
) -> io::Result<CopySummary> {
    let sequence = format_osc52(text);
    writer.write_all(sequence.as_bytes())?;
    writer.flush()?;

    if !is_ssh {
        local_writer(text);
    }

    let (lines, bytes) = crate::transcript::text_line_and_byte_counts(text);

    Ok(CopySummary {
        lines,
        bytes,
        exceeds_limit: bytes > OSC52_LARGE_PAYLOAD_BYTES,
    })
}

fn write_local_clipboard(text: &str) {
    #[cfg(target_os = "macos")]
    {
        _ = run_cli_stdin("pbcopy", &[], text.as_bytes());
    }

    #[cfg(not(target_os = "macos"))]
    {
        let wayland = env::var("WAYLAND_DISPLAY").ok();
        let display = env::var("DISPLAY").ok();
        let wsl_distro = env::var("WSL_DISTRO_NAME").ok();
        let wsl_interop = env::var("WSL_INTEROP").ok();
        _ = write_unix_clipboard_with(
            wayland.as_deref(),
            display.as_deref(),
            wsl_distro.as_deref(),
            wsl_interop.as_deref(),
            text,
            &mut run_cli_stdin,
        );
    }
}

// Redirect stdout and stderr to null so `xclip` and `wl-copy` background clipboard holders exit
// their parent process immediately without hanging on inherited pipes.
fn run_cli_stdin(program: &str, args: &[&str], input: &[u8]) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(input).is_err()
    {
        _ = child.wait();
        return false;
    }
    child.wait().is_ok_and(|status| status.success())
}

#[cfg(any(test, not(target_os = "macos")))]
fn write_unix_clipboard_with(
    wayland: Option<&str>,
    display: Option<&str>,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
    text: &str,
    run: &mut impl FnMut(&str, &[&str], &[u8]) -> bool,
) -> bool {
    let bytes = text.as_bytes();
    if wayland.is_some_and(|val| !val.trim().is_empty()) && run("wl-copy", &[], bytes) {
        return true;
    }
    if display.is_some_and(|val| !val.trim().is_empty())
        && run("xclip", &["-selection", "clipboard"], bytes)
    {
        return true;
    }
    if (wsl_distro.is_some_and(|val| !val.trim().is_empty())
        || wsl_interop.is_some_and(|val| !val.trim().is_empty()))
        && run("clip.exe", &[], bytes)
    {
        return true;
    }
    false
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

pub(crate) fn read_local_clipboard() -> Result<ClipboardContent> {
    #[cfg(target_os = "macos")]
    {
        read_macos_clipboard()
    }

    #[cfg(not(target_os = "macos"))]
    {
        read_unix_clipboard()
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

    let Ok(output) = Command::new("osascript")
        .arg("-e")
        .arg(MACOS_IMAGE_SCRIPT)
        .arg("--")
        .arg(tmp.path())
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

#[cfg(not(target_os = "macos"))]
fn run_cli_capture(program: &str, args: &[&str]) -> io::Result<(bool, Vec<u8>)> {
    let output = Command::new(program).args(args).output()?;
    Ok((output.status.success(), output.stdout))
}

#[cfg(not(target_os = "macos"))]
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

#[cfg(any(test, not(target_os = "macos")))]
fn read_unix_clipboard_with(
    wayland: Option<&str>,
    display: Option<&str>,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<ClipboardContent> {
    if wayland.is_some_and(|val| !val.trim().is_empty())
        && let Some(content) = read_cli_clipboard(
            "wl-paste",
            "Wayland",
            &["--list-types"],
            &["--no-newline", "--type"],
            &[],
            &["--no-newline"],
            run,
        )?
    {
        return Ok(content);
    }

    if display.is_some_and(|val| !val.trim().is_empty())
        && let Some(content) = read_cli_clipboard(
            "xclip",
            "X11",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"],
            &["-selection", "clipboard", "-t"],
            &["-o"],
            &["-selection", "clipboard", "-o"],
            run,
        )?
    {
        return Ok(content);
    }

    if (wsl_distro.is_some_and(|val| !val.trim().is_empty())
        || wsl_interop.is_some_and(|val| !val.trim().is_empty()))
        && let Some(content) = read_powershell_clipboard_with(run)?
    {
        return Ok(content);
    }

    bail!("no supported clipboard tool available (install `wl-paste` on Wayland or `xclip` on X11)")
}

#[cfg(any(test, not(target_os = "macos")))]
fn pick_preferred_image_mime(targets_output: &str) -> Option<&'static str> {
    SUPPORTED_IMAGE_MIMES
        .iter()
        .copied()
        .find(|&candidate| targets_output.lines().any(|line| line.trim() == candidate))
}

#[cfg(any(test, not(target_os = "macos")))]
fn read_cli_clipboard(
    program: &str,
    label: &str,
    list_args: &[&str],
    image_prefix: &[&str],
    image_suffix: &[&str],
    text_args: &[&str],
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<ClipboardContent>> {
    match run(program, list_args) {
        Ok((true, types_bytes)) => {
            let types = String::from_utf8_lossy(&types_bytes);
            if let Some(mime) = pick_preferred_image_mime(&types) {
                let mut args = Vec::with_capacity(image_prefix.len() + 1 + image_suffix.len());
                args.extend_from_slice(image_prefix);
                args.push(mime);
                args.extend_from_slice(image_suffix);
                let (ok, stdout) = run(program, &args)
                    .with_context(|| format!("failed to invoke `{program}` for image"))?;
                if ok && !stdout.is_empty() {
                    return Ok(Some(decode_clipboard_image(mime, stdout)?));
                }
            }
        }
        Ok((false, _)) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("failed to invoke `{program}`")),
    }

    let (ok, stdout) =
        run(program, text_args).with_context(|| format!("failed to invoke `{program}`"))?;
    if ok && !stdout.is_empty() {
        let text = String::from_utf8(stdout)
            .with_context(|| format!("`{program}` output is not valid UTF-8"))?;
        return Ok(Some(ClipboardContent::Text(text)));
    }

    bail!("{label} clipboard is empty")
}

#[cfg(any(test, not(target_os = "macos")))]
fn read_powershell_clipboard_with(
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<ClipboardContent>> {
    match run(
        "powershell.exe",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WSL_CLIPBOARD_IMAGE_SCRIPT,
        ],
    ) {
        Ok((true, stdout)) => {
            let b64: String = String::from_utf8_lossy(&stdout)
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            if !b64.is_empty() {
                let bytes = STANDARD
                    .decode(&b64)
                    .context("invalid base64 image from powershell.exe")?;
                return Ok(Some(decode_clipboard_image("image/png", bytes)?));
            }
        }
        Ok((false, _)) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("failed to invoke `powershell.exe`"),
    }

    let (ok, stdout) = match run(
        "powershell.exe",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Clipboard -Raw",
        ],
    ) {
        Ok(res) => res,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("failed to invoke `powershell.exe`"),
    };
    if !ok {
        bail!("`powershell.exe` exited with non-zero status");
    }
    let text = String::from_utf8(stdout)
        .context("`powershell.exe` clipboard output is not valid UTF-8")?;
    let trimmed = text.trim_end_matches(['\r', '\n']).to_owned();
    if trimmed.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(Some(ClipboardContent::Text(trimmed)))
}

#[cfg(test)]
mod tests;
