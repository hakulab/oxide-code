use std::io;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::{ClipboardContent, decode_clipboard_image};

const POWERSHELL_BINS: &[&str] = &["powershell.exe", "pwsh.exe"];

pub(super) const IMAGE_SCRIPT: &str = include_str!("wsl/image.ps1");
pub(super) const READ_SCRIPT: &str = include_str!("wsl/read.ps1");
pub(super) const WRITE_SCRIPT: &str = include_str!("wsl/write.ps1");

pub(super) fn write_with(text: &str, run: &mut impl FnMut(&str, &[&str], &[u8]) -> bool) -> bool {
    let bytes = text.as_bytes();
    // `clip.exe` decodes stdin using the Windows ANSI code page (such as CP936 on Chinese
    // locales), which corrupts non-ASCII UTF-8 bytes into garbled text, and truncates at NUL.
    if text.is_ascii() && !text.contains('\0') && run("clip.exe", &[], bytes) {
        return true;
    }

    let args = powershell_args(WRITE_SCRIPT);
    POWERSHELL_BINS
        .iter()
        .any(|program| run(program, &args, bytes))
}

pub(super) fn read_with(
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<ClipboardContent>> {
    let Some((_, img_ok, img_stdout)) = run_powershell_capture(IMAGE_SCRIPT, run)? else {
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

    let Some((program, ok, stdout)) = run_powershell_capture(READ_SCRIPT, run)? else {
        return Ok(None);
    };
    if !ok {
        bail!("`{program}` exited with non-zero status");
    }
    let text = String::from_utf8(stdout)
        .with_context(|| format!("`{program}` clipboard output is not valid UTF-8"))?;
    if text.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(Some(ClipboardContent::Text(text)))
}

fn run_powershell_capture(
    script: &str,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<Option<(&'static str, bool, Vec<u8>)>> {
    let args = powershell_args(script);
    let mut last_failure: Option<(&'static str, Vec<u8>)> = None;
    for &program in POWERSHELL_BINS {
        match run(program, &args) {
            Ok((true, stdout)) => return Ok(Some((program, true, stdout))),
            Ok((false, stdout)) => last_failure = Some((program, stdout)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("failed to invoke `{program}`")),
        }
    }
    Ok(last_failure.map(|(program, stdout)| (program, false, stdout)))
}

fn powershell_args(script: &str) -> [&str; 4] {
    ["-NoProfile", "-NonInteractive", "-Command", script]
}
