//! Clipboard copy (OSC 52 + best-effort local OS write) and SSH-aware local OS clipboard read.

use std::env;
#[cfg(any(test, not(target_os = "macos")))]
use std::io::Read as _;
use std::io::{self, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ox_core::attachments::infer_media_type;

/// Raw payload size threshold (75 KiB) above which some terminals truncate OSC 52 writes.
pub(crate) const OSC52_LARGE_PAYLOAD_BYTES: usize = 75 * 1024;

const SUPPORTED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const CLI_TIMEOUT: Duration = Duration::from_secs(5);
const CLI_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[cfg(target_os = "macos")]
const MACOS_IMAGE_SCRIPT: &str = include_str!("clipboard/macos_image.applescript");

#[cfg(any(test, not(target_os = "macos")))]
const WSL_POWERSHELL_BINS: &[&str] = &["powershell.exe", "pwsh.exe"];

#[cfg(any(test, not(target_os = "macos")))]
const WSL_CLIPBOARD_IMAGE_SCRIPT: &str = include_str!("clipboard/wsl_clipboard.ps1");

#[cfg(any(test, not(target_os = "macos")))]
const WSL_CLIPBOARD_READ_SCRIPT: &str = include_str!("clipboard/wsl_read_clipboard.ps1");

#[cfg(any(test, not(target_os = "macos")))]
const WSL_CLIPBOARD_WRITE_SCRIPT: &str = include_str!("clipboard/wsl_write_clipboard.ps1");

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
        _ = run_cli_stdin("pbcopy", &[], text.as_bytes());
    }

    #[cfg(not(target_os = "macos"))]
    {
        let env_cfg = UnixClipboardEnv::from_env();
        _ = write_unix_clipboard_with(&env_cfg, text, &mut run_cli_stdin);
    }
}

// Redirect stdout and stderr to null so `xclip` and `wl-copy` background clipboard holders exit
// their parent process immediately without hanging on inherited pipes.
fn run_cli_stdin(program: &str, args: &[&str], input: &[u8]) -> bool {
    run_cli_stdin_with_timeout(program, args, input, CLI_TIMEOUT)
}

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
    let write_ok = child
        .stdin
        .take()
        .is_none_or(|mut stdin| stdin.write_all(input).is_ok());
    wait_child_with_timeout(&mut child, timeout)
        .ok()
        .flatten()
        .is_some_and(|status| status.success())
        && write_ok
}

fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    _ = child.kill();
                    _ = child.wait();
                    return Ok(None);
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

#[cfg(any(test, not(target_os = "macos")))]
struct UnixClipboardEnv {
    wayland: Option<String>,
    display: Option<String>,
    wsl_distro: Option<String>,
    wsl_interop: Option<String>,
}

#[cfg(any(test, not(target_os = "macos")))]
impl UnixClipboardEnv {
    #[cfg(not(target_os = "macos"))]
    fn from_env() -> Self {
        Self {
            wayland: env::var("WAYLAND_DISPLAY").ok(),
            display: env::var("DISPLAY").ok(),
            wsl_distro: env::var("WSL_DISTRO_NAME").ok(),
            wsl_interop: env::var("WSL_INTEROP").ok(),
        }
    }

    #[cfg(test)]
    fn from_parts(
        wayland: Option<&str>,
        display: Option<&str>,
        wsl_distro: Option<&str>,
        wsl_interop: Option<&str>,
    ) -> Self {
        Self {
            wayland: wayland.map(str::to_owned),
            display: display.map(str::to_owned),
            wsl_distro: wsl_distro.map(str::to_owned),
            wsl_interop: wsl_interop.map(str::to_owned),
        }
    }

    fn has_wayland(&self) -> bool {
        self.wayland
            .as_deref()
            .is_some_and(|val| !val.trim().is_empty())
    }

    fn has_x11(&self) -> bool {
        self.display
            .as_deref()
            .is_some_and(|val| !val.trim().is_empty())
    }

    fn has_wsl(&self) -> bool {
        self.wsl_distro
            .as_deref()
            .is_some_and(|val| !val.trim().is_empty())
            || self
                .wsl_interop
                .as_deref()
                .is_some_and(|val| !val.trim().is_empty())
    }
}

#[cfg(any(test, not(target_os = "macos")))]
fn write_unix_clipboard_with(
    env_cfg: &UnixClipboardEnv,
    text: &str,
    run: &mut impl FnMut(&str, &[&str], &[u8]) -> bool,
) -> bool {
    let bytes = text.as_bytes();
    if env_cfg.has_wayland() && run("wl-copy", &[], bytes) {
        return true;
    }
    if env_cfg.has_x11() && run("xclip", &["-selection", "clipboard"], bytes) {
        return true;
    }
    if env_cfg.has_wsl() && write_wsl_clipboard_with(text, run) {
        return true;
    }
    false
}

#[cfg(any(test, not(target_os = "macos")))]
fn write_wsl_clipboard_with(
    text: &str,
    run: &mut impl FnMut(&str, &[&str], &[u8]) -> bool,
) -> bool {
    let bytes = text.as_bytes();
    // `clip.exe` decodes stdin using the Windows ANSI code page (such as CP936 on Chinese
    // locales), which corrupts non-ASCII UTF-8 bytes into garbled text, and truncates at NUL.
    if text.is_ascii() && !text.contains('\0') && run("clip.exe", &[], bytes) {
        return true;
    }

    let args = [
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        WSL_CLIPBOARD_WRITE_SCRIPT,
    ];
    WSL_POWERSHELL_BINS
        .iter()
        .any(|program| run(program, &args, bytes))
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
    run_cli_capture_with_timeout(program, args, CLI_TIMEOUT)
}

#[cfg(any(test, not(target_os = "macos")))]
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
    let Some(status) = wait_child_with_timeout(&mut child, timeout)? else {
        if let Some(handle) = stdout_handle {
            _ = handle.join();
        }
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("`{program}` timed out"),
        ));
    };
    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok((status.success(), stdout))
}

#[cfg(not(target_os = "macos"))]
fn read_unix_clipboard() -> Result<ClipboardContent> {
    let env_cfg = UnixClipboardEnv::from_env();
    read_unix_clipboard_env(&env_cfg, &mut run_cli_capture)
}

#[cfg(test)]
fn read_unix_clipboard_with(
    wayland: Option<&str>,
    display: Option<&str>,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<ClipboardContent> {
    let env_cfg = UnixClipboardEnv::from_parts(wayland, display, wsl_distro, wsl_interop);
    read_unix_clipboard_env(&env_cfg, run)
}

#[cfg(any(test, not(target_os = "macos")))]
fn read_unix_clipboard_env(
    env_cfg: &UnixClipboardEnv,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<ClipboardContent> {
    if env_cfg.has_wayland()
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

    if env_cfg.has_x11()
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

    if env_cfg.has_wsl()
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
    let Some((_, img_ok, img_stdout)) =
        run_wsl_powershell_capture(WSL_CLIPBOARD_IMAGE_SCRIPT, run)?
    else {
        return Ok(None);
    };
    if img_ok {
        let b64: String = String::from_utf8_lossy(&img_stdout)
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !b64.is_empty() {
            let bytes = STANDARD
                .decode(&b64)
                .context("invalid base64 image from powershell")?;
            return Ok(Some(decode_clipboard_image("image/png", bytes)?));
        }
    }

    let Some((program, ok, stdout)) = run_wsl_powershell_capture(WSL_CLIPBOARD_READ_SCRIPT, run)?
    else {
        return Ok(None);
    };
    if !ok {
        bail!("`{program}` exited with non-zero status");
    }
    let text = String::from_utf8(stdout)
        .with_context(|| format!("`{program}` clipboard output is not valid UTF-8"))?;
    let trimmed = text.trim_end_matches(['\r', '\n']).to_owned();
    if trimmed.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(Some(ClipboardContent::Text(trimmed)))
}

#[cfg(any(test, not(target_os = "macos")))]
fn run_wsl_powershell_capture(
    script: &str,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<(&'static str, bool, Vec<u8>)>> {
    let args = ["-NoProfile", "-NonInteractive", "-Command", script];
    let mut last_failure: Option<(&'static str, Vec<u8>)> = None;
    for &program in WSL_POWERSHELL_BINS {
        match run(program, &args) {
            Ok((true, stdout)) => return Ok(Some((program, true, stdout))),
            Ok((false, stdout)) => last_failure = Some((program, stdout)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("failed to invoke `{program}`")),
        }
    }
    Ok(last_failure.map(|(program, stdout)| (program, false, stdout)))
}

#[cfg(test)]
mod tests;
