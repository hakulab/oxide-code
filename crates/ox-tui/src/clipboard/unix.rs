#[cfg(not(target_os = "macos"))]
use std::env;
use std::io;

use anyhow::{Context as _, Result, bail};

use super::{ClipboardContent, SUPPORTED_IMAGE_MIMES, decode_clipboard_image, wsl};
#[cfg(not(target_os = "macos"))]
use super::{run_cli_capture, run_cli_stdin};

pub(super) struct UnixClipboardEnv {
    wayland: Option<String>,
    display: Option<String>,
    wsl_distro: Option<String>,
    wsl_interop: Option<String>,
}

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
    pub(super) fn from_parts(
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

#[cfg(not(target_os = "macos"))]
pub(super) fn write(text: &str) {
    let env_cfg = UnixClipboardEnv::from_env();
    _ = write_with(&env_cfg, text, &mut run_cli_stdin);
}

pub(super) fn write_with(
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
    if env_cfg.has_wsl() && wsl::write_with(text, run) {
        return true;
    }
    false
}

#[cfg(not(target_os = "macos"))]
pub(super) fn read() -> Result<ClipboardContent> {
    let env_cfg = UnixClipboardEnv::from_env();
    read_env(&env_cfg, &mut run_cli_capture)
}

#[cfg(test)]
pub(super) fn read_with(
    wayland: Option<&str>,
    display: Option<&str>,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
    run: &mut impl FnMut(&str, &[&str]) -> io::Result<(bool, Vec<u8>)>,
) -> Result<ClipboardContent> {
    let env_cfg = UnixClipboardEnv::from_parts(wayland, display, wsl_distro, wsl_interop);
    read_env(&env_cfg, run)
}

fn read_env(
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
        && let Some(content) = wsl::read_with(run)?
    {
        return Ok(content);
    }

    bail!("no supported clipboard tool available (install `wl-paste` on Wayland or `xclip` on X11)")
}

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

pub(super) fn pick_preferred_image_mime(targets_output: &str) -> Option<&'static str> {
    SUPPORTED_IMAGE_MIMES
        .iter()
        .copied()
        .find(|&candidate| targets_output.lines().any(|line| line.trim() == candidate))
}
