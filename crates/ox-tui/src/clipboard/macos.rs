use std::io;

use anyhow::{Context as _, Result, bail};

use super::{ClipboardContent, decode_clipboard_image};
#[cfg(target_os = "macos")]
use super::{run_cli_capture, run_cli_stdin};

const IMAGE_SCRIPT: &str = include_str!("macos/image.applescript");

#[cfg(target_os = "macos")]
pub(super) fn write(text: &str) {
    _ = run_cli_stdin("pbcopy", &[], text.as_bytes());
}

#[cfg(target_os = "macos")]
pub(super) fn read() -> Result<ClipboardContent> {
    read_with(run_cli_capture)
}

pub(super) fn read_with<F>(mut run_cli: F) -> Result<ClipboardContent>
where
    F: FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
{
    if let Some(image) = read_image_with(&mut run_cli)? {
        return Ok(image);
    }

    let (ok, stdout) = run_cli("pbpaste", &[]).context("failed to invoke `pbpaste`")?;
    if !ok {
        bail!("`pbpaste` exited with non-zero status");
    }
    let text = String::from_utf8(stdout).context("`pbpaste` output is not valid UTF-8")?;
    if text.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(ClipboardContent::Text(text))
}

fn read_image_with<F>(run_cli: &mut F) -> Result<Option<ClipboardContent>>
where
    F: FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
{
    let tmp = tempfile::NamedTempFile::new().context("failed to create temp clipboard file")?;
    let Some(tmp_path) = tmp.path().to_str() else {
        return Ok(None);
    };

    let Ok((true, stdout)) = run_cli("osascript", &["-e", IMAGE_SCRIPT, "--", tmp_path]) else {
        return Ok(None);
    };

    let declared = String::from_utf8_lossy(&stdout).trim().to_owned();
    if declared.is_empty() {
        return Ok(None);
    }

    let bytes = std::fs::read(tmp.path()).context("failed to read clipboard image temp file")?;
    if bytes.is_empty() {
        return Ok(None);
    }

    Ok(Some(decode_clipboard_image(&declared, bytes)?))
}
