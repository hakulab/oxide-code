//! Terminal lifecycle guard, screen-mode transitions, and external editor launch.

use std::env;
use std::fs;
use std::io;
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use super::EditorOutcome;

pub(super) struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    mouse_capture: bool,
    keyboard_enhancement: bool,
}

impl TerminalGuard {
    pub(super) fn enter(mouse_capture: bool) -> Result<Self> {
        enable_raw_mode()?;
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        let mut stdout = io::stdout();
        if let Err(err) = enter_screen(&mut stdout, mouse_capture, keyboard_enhancement) {
            _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self {
                terminal,
                mouse_capture,
                keyboard_enhancement,
            }),

            Err(err) => {
                _ = leave_screen(&mut io::stdout(), mouse_capture, keyboard_enhancement);
                _ = disable_raw_mode();
                Err(err.into())
            }
        }
    }

    pub(super) const fn keyboard_enhancement(&self) -> bool {
        self.keyboard_enhancement
    }

    pub(super) fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<io::Stdout>> {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        _ = disable_raw_mode();
        _ = leave_screen(
            self.terminal.backend_mut(),
            self.mouse_capture,
            self.keyboard_enhancement,
        );
        _ = self.terminal.show_cursor();
    }
}

pub(super) fn enter_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    execute!(writer, EnterAlternateScreen, EnableBracketedPaste)?;
    if mouse_capture {
        execute!(writer, EnableMouseCapture)?;
    }
    if keyboard_enhancement {
        execute!(
            writer,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

pub(super) fn leave_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    if keyboard_enhancement {
        execute!(writer, PopKeyboardEnhancementFlags)?;
    }
    if mouse_capture {
        execute!(writer, DisableMouseCapture)?;
    }
    execute!(writer, DisableBracketedPaste, LeaveAlternateScreen)
}

pub(super) fn suspend_and_edit(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    initial: &str,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> Result<EditorOutcome> {
    disable_raw_mode()?;
    if let Err(err) = leave_screen(terminal.backend_mut(), mouse_capture, keyboard_enhancement) {
        _ = enable_raw_mode();
        return Err(err.into());
    }
    _ = terminal.show_cursor();

    let editor_cmd = resolve_editor_command();
    let edit_result = open_in_external_editor_with(&editor_cmd, initial);

    let enter_err = enter_screen(terminal.backend_mut(), mouse_capture, keyboard_enhancement).err();
    let raw_err = enable_raw_mode().err();
    let clear_err = terminal.clear().err();

    if let Some(err) = enter_err.or(raw_err).or(clear_err) {
        return Err(err.into());
    }
    Ok(match edit_result {
        Ok(edited) => EditorOutcome::Updated(edited),
        Err(err) => EditorOutcome::Failed(err),
    })
}

fn resolve_editor_command() -> String {
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(value) = env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "vi".to_owned()
}

pub(super) fn open_in_external_editor_with(editor_cmd: &str, initial: &str) -> Result<String> {
    let mut parts = editor_cmd.split_whitespace();
    let Some(program) = parts.next() else {
        bail!("editor command is empty");
    };

    let temp = tempfile::Builder::new()
        .prefix("ox-prompt-")
        .suffix(".md")
        .tempfile()
        .context("create temporary prompt file")?;
    fs::write(temp.path(), initial).context("write initial prompt to temporary file")?;

    let status = Command::new(program)
        .args(parts)
        .arg(temp.path())
        .status()
        .with_context(|| format!("launch external editor `{program}`"))?;
    if !status.success() {
        bail!("external editor `{program}` exited with status {status}");
    }

    let content = fs::read_to_string(temp.path()).context("read edited prompt")?;
    let trimmed = content
        .strip_suffix("\r\n")
        .or_else(|| content.strip_suffix('\n'))
        .unwrap_or(&content);
    Ok(trimmed.to_owned())
}
