use anyhow::{Context as _, Result, bail};

use super::{ClipboardContent, decode_clipboard_image, run_cli_capture, run_cli_stdin};

const IMAGE_SCRIPT: &str = include_str!("macos/image.applescript");

pub(super) fn write(text: &str) {
    _ = run_cli_stdin("pbcopy", &[], text.as_bytes());
}

pub(super) fn read() -> Result<ClipboardContent> {
    if let Some(image) = read_image()? {
        return Ok(image);
    }

    let (ok, stdout) = run_cli_capture("pbpaste", &[]).context("failed to invoke `pbpaste`")?;
    if !ok {
        bail!("`pbpaste` exited with non-zero status");
    }
    let text = String::from_utf8(stdout).context("`pbpaste` output is not valid UTF-8")?;
    if text.is_empty() {
        bail!("clipboard is empty");
    }
    Ok(ClipboardContent::Text(text))
}

fn read_image() -> Result<Option<ClipboardContent>> {
    let tmp = tempfile::NamedTempFile::new().context("failed to create temp clipboard file")?;
    let Some(tmp_path) = tmp.path().to_str() else {
        return Ok(None);
    };

    let Ok((true, stdout)) = run_cli_capture("osascript", &["-e", IMAGE_SCRIPT, "--", tmp_path])
    else {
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
