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
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, supports_keyboard_enhancement,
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

fn enter_screen(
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

fn reenter_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    execute!(writer, EnterAlternateScreen, EnableBracketedPaste)?;
    if mouse_capture {
        execute!(writer, EnableMouseCapture)?;
    }
    if keyboard_enhancement {
        // Pop before pushing so repeated resumes (such as `Ctrl+Z` followed by
        // `SIGCONT`, or external `SIGSTOP` -> `SIGCONT`) keep the Kitty keyboard
        // stack depth at 1. Popping an empty stack is a protocol no-op.
        execute!(
            writer,
            PopKeyboardEnhancementFlags,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

fn leave_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    execute!(writer, EndSynchronizedUpdate)?;
    if keyboard_enhancement {
        execute!(writer, PopKeyboardEnhancementFlags)?;
    }
    if mouse_capture {
        execute!(writer, DisableMouseCapture)?;
    }
    execute!(writer, DisableBracketedPaste, LeaveAlternateScreen)
}

pub(super) fn suspend_terminal(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> Result<()> {
    suspend_terminal_with(
        terminal,
        |_| disable_raw_mode(),
        |t| leave_screen(t.backend_mut(), mouse_capture, keyboard_enhancement),
        |_| enable_raw_mode(),
        Terminal::show_cursor,
    )
}

fn suspend_terminal_with<T>(
    state: &mut T,
    disable_raw: impl FnOnce(&mut T) -> io::Result<()>,
    leave: impl FnOnce(&mut T) -> io::Result<()>,
    enable_raw: impl FnOnce(&mut T) -> io::Result<()>,
    show_cursor: impl FnOnce(&mut T) -> io::Result<()>,
) -> Result<()> {
    disable_raw(state)?;
    if let Err(err) = leave(state) {
        _ = enable_raw(state);
        return Err(err.into());
    }
    _ = show_cursor(state);
    Ok(())
}

pub(super) fn resume_terminal(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> Result<()> {
    resume_terminal_with(
        terminal,
        |t| reenter_screen(t.backend_mut(), mouse_capture, keyboard_enhancement),
        |_| enable_raw_mode(),
        Terminal::clear,
    )
}

fn resume_terminal_with<T>(
    state: &mut T,
    reenter: impl FnOnce(&mut T) -> io::Result<()>,
    enable_raw: impl FnOnce(&mut T) -> io::Result<()>,
    clear: impl FnOnce(&mut T) -> io::Result<()>,
) -> Result<()> {
    let enter_err = reenter(state).err();
    let raw_err = enable_raw(state).err();
    let clear_err = clear(state).err();

    if let Some(err) = enter_err.or(raw_err).or(clear_err) {
        return Err(err.into());
    }
    Ok(())
}

pub(super) fn suspend_and_resume(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> Result<()> {
    suspend_and_resume_with(
        terminal,
        |t| suspend_terminal(t, mouse_capture, keyboard_enhancement),
        |_| rustix::process::kill_current_process_group(rustix::process::Signal::TSTP),
        |t| resume_terminal(t, mouse_capture, keyboard_enhancement),
    )
}

fn suspend_and_resume_with<T>(
    state: &mut T,
    suspend: impl FnOnce(&mut T) -> Result<()>,
    stop: impl FnOnce(&mut T) -> rustix::io::Result<()>,
    resume: impl FnOnce(&mut T) -> Result<()>,
) -> Result<()> {
    suspend(state)?;
    let stop_res = stop(state);
    let resume_res = resume(state);
    resume_res.and_then(|()| stop_res.map_err(Into::into))
}

pub(super) fn suspend_and_edit(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    initial: &str,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> Result<EditorOutcome> {
    suspend_terminal(terminal, mouse_capture, keyboard_enhancement)?;

    let editor_cmd = resolve_editor_command();
    let edit_result = open_in_external_editor_with(&editor_cmd, initial);

    resume_terminal(terminal, mouse_capture, keyboard_enhancement)?;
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

fn open_in_external_editor_with(editor_cmd: &str, initial: &str) -> Result<String> {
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;

    use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
    use crossterm::execute;
    use crossterm::terminal::{EndSynchronizedUpdate, LeaveAlternateScreen};
    use indoc::indoc;

    use super::{
        enter_screen, leave_screen, open_in_external_editor_with, reenter_screen,
        resume_terminal_with, suspend_and_resume_with, suspend_terminal_with,
    };

    #[test]
    fn open_in_external_editor_with_round_trips_strips_newline_and_reports_errors() {
        let temp = tempfile::TempDir::new().expect("create tempdir");

        // Script appends " updated\n" to the file passed as $1.
        let lf_script = temp.path().join("edit_lf.sh");
        fs::write(
            &lf_script,
            indoc! {r#"
                content=$(cat "$1")
                printf '%s updated\n' "$content" > "$1"
            "#},
        )
        .expect("write lf script");
        let edited = open_in_external_editor_with(&format!("sh {}", lf_script.display()), "draft")
            .expect("LF editor round-trip should succeed");
        assert_eq!(edited, "draft updated");

        // Script writes CRLF trailing newline.
        let crlf_script = temp.path().join("edit_crlf.sh");
        fs::write(
            &crlf_script,
            indoc! {r#"
                printf 'hello\r\n' > "$1"
            "#},
        )
        .expect("write crlf script");
        let edited_crlf =
            open_in_external_editor_with(&format!("sh {}", crlf_script.display()), "")
                .expect("CRLF editor round-trip should succeed");
        assert_eq!(edited_crlf, "hello");

        // Non-zero exit status returns an error.
        let fail_script = temp.path().join("edit_fail.sh");
        fs::write(&fail_script, "exit 1\n").expect("write fail script");
        let err = open_in_external_editor_with(&format!("sh {}", fail_script.display()), "draft")
            .expect_err("non-zero editor exit should error");
        assert!(err.to_string().contains("exited with status"));

        // Empty editor command returns an error.
        let empty_err =
            open_in_external_editor_with("   ", "draft").expect_err("empty command should error");
        assert!(empty_err.to_string().contains("empty"));
    }

    #[test]
    fn enter_and_leave_screen_toggle_keyboard_enhancement() {
        let mut enabled = Vec::new();
        enter_screen(&mut enabled, false, true).expect("enter_screen should succeed");
        let enter_seq = String::from_utf8(enabled).expect("valid utf-8");
        assert!(
            enter_seq.contains("\x1b[>1u"),
            "expected Kitty keyboard enhancement push sequence, got: {enter_seq:?}"
        );

        let mut leave_enabled = Vec::new();
        leave_screen(&mut leave_enabled, false, true).expect("leave_screen should succeed");
        let leave_seq = String::from_utf8(leave_enabled).expect("valid utf-8");
        assert!(
            leave_seq.contains("\x1b[<1u"),
            "expected Kitty keyboard enhancement pop sequence, got: {leave_seq:?}"
        );

        let mut disabled = Vec::new();
        enter_screen(&mut disabled, false, false).expect("enter_screen should succeed");
        leave_screen(&mut disabled, false, false).expect("leave_screen should succeed");
        let disabled_seq = String::from_utf8(disabled).expect("valid utf-8");
        assert!(!disabled_seq.contains("\x1b[>1u"));
        assert!(!disabled_seq.contains("\x1b[<1u"));
    }

    #[test]
    fn reenter_screen_pops_before_pushing_keyboard_enhancement() {
        let mut enable_mouse_seq = Vec::new();
        execute!(&mut enable_mouse_seq, EnableMouseCapture).expect("encode EnableMouseCapture");

        for (mouse_capture, keyboard_enhancement) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut out = Vec::new();
            reenter_screen(&mut out, mouse_capture, keyboard_enhancement)
                .expect("reenter_screen should succeed");
            let has_mouse = out
                .windows(enable_mouse_seq.len())
                .any(|w| w == enable_mouse_seq.as_slice());
            assert_eq!(has_mouse, mouse_capture);

            let seq = String::from_utf8(out).expect("valid utf-8");
            if keyboard_enhancement {
                let pop_pos = seq
                    .find("\x1b[<1u")
                    .expect("reenter_screen must pop keyboard enhancement flags");
                let push_pos = seq
                    .find("\x1b[>1u")
                    .expect("reenter_screen must push keyboard enhancement flags");
                assert!(
                    pop_pos < push_pos,
                    "PopKeyboardEnhancementFlags must precede PushKeyboardEnhancementFlags, got: {seq:?}"
                );
            } else {
                assert!(!seq.contains("\x1b[<1u"));
                assert!(!seq.contains("\x1b[>1u"));
            }
        }
    }

    fn record_io_ok(tag: &'static str) -> impl FnOnce(&mut Vec<&'static str>) -> io::Result<()> {
        move |steps| {
            steps.push(tag);
            Ok(())
        }
    }

    fn record_io_err(
        tag: &'static str,
        msg: &'static str,
    ) -> impl FnOnce(&mut Vec<&'static str>) -> io::Result<()> {
        move |steps| {
            steps.push(tag);
            Err(io::Error::other(msg))
        }
    }

    #[test]
    fn suspend_and_resume_helpers_preserve_ordering_and_rollback_on_errors() {
        let mut steps = Vec::new();
        suspend_terminal_with(
            &mut steps,
            record_io_ok("disable_raw"),
            record_io_ok("leave"),
            record_io_ok("enable_raw"),
            record_io_ok("show_cursor"),
        )
        .expect("suspend_terminal_with happy path");
        assert_eq!(steps, ["disable_raw", "leave", "show_cursor"]);

        let mut raw_err_steps = Vec::new();
        let err = suspend_terminal_with(
            &mut raw_err_steps,
            record_io_err("disable_raw", "disable failed"),
            record_io_ok("leave"),
            record_io_ok("enable_raw"),
            record_io_ok("show_cursor"),
        )
        .expect_err("disable_raw error should propagate");
        assert!(err.to_string().contains("disable failed"));
        assert_eq!(raw_err_steps, ["disable_raw"]);

        let mut rollback_steps = Vec::new();
        let err = suspend_terminal_with(
            &mut rollback_steps,
            record_io_ok("disable_raw"),
            record_io_err("leave", "leave failed"),
            record_io_ok("enable_raw"),
            record_io_ok("show_cursor"),
        )
        .expect_err("leave error should propagate");
        assert!(err.to_string().contains("leave failed"));
        assert_eq!(rollback_steps, ["disable_raw", "leave", "enable_raw"]);

        let mut resume_steps = Vec::new();
        resume_terminal_with(
            &mut resume_steps,
            record_io_ok("reenter"),
            record_io_ok("enable_raw"),
            record_io_ok("clear"),
        )
        .expect("resume_terminal_with happy path");
        assert_eq!(resume_steps, ["reenter", "enable_raw", "clear"]);

        let mut err_steps = Vec::new();
        let err = resume_terminal_with(
            &mut err_steps,
            record_io_err("reenter", "reenter failed"),
            record_io_err("enable_raw", "raw failed"),
            record_io_ok("clear"),
        )
        .expect_err("reenter error should surface");
        assert!(err.to_string().contains("reenter failed"));
        assert_eq!(err_steps, ["reenter", "enable_raw", "clear"]);

        let mut clear_err_steps = Vec::new();
        let err = resume_terminal_with(
            &mut clear_err_steps,
            record_io_ok("reenter"),
            record_io_ok("enable_raw"),
            record_io_err("clear", "clear failed"),
        )
        .expect_err("clear error should surface");
        assert!(err.to_string().contains("clear failed"));
        assert_eq!(clear_err_steps, ["reenter", "enable_raw", "clear"]);
    }

    #[test]
    fn suspend_and_resume_with_always_resumes_and_prioritizes_resume_error() {
        let mut order = Vec::new();
        suspend_and_resume_with(
            &mut order,
            |s| {
                s.push("suspend");
                Ok(())
            },
            |s| {
                s.push("stop");
                Ok(())
            },
            |s| {
                s.push("resume");
                Ok(())
            },
        )
        .expect("suspend_and_resume_with happy path");
        assert_eq!(order, ["suspend", "stop", "resume"]);

        let mut stop_err_order = Vec::new();
        let err = suspend_and_resume_with(
            &mut stop_err_order,
            |s| {
                s.push("suspend");
                Ok(())
            },
            |s| {
                s.push("stop");
                Err(rustix::io::Errno::PERM)
            },
            |s| {
                s.push("resume");
                Ok(())
            },
        )
        .expect_err("stop error should surface after resume");
        assert_eq!(stop_err_order, ["suspend", "stop", "resume"]);
        assert_ne!(err.to_string(), "");

        let mut unit = ();
        let err = suspend_and_resume_with(
            &mut unit,
            |()| Ok(()),
            |()| Err(rustix::io::Errno::PERM),
            |()| anyhow::bail!("resume failed"),
        )
        .expect_err("resume error should take precedence");
        assert!(err.to_string().contains("resume failed"));

        let err = suspend_and_resume_with(
            &mut unit,
            |()| anyhow::bail!("suspend failed"),
            |()| Ok(()),
            |()| Ok(()),
        )
        .expect_err("suspend error should short-circuit");
        assert!(err.to_string().contains("suspend failed"));
    }

    #[test]
    fn enter_and_leave_screen_omit_mouse_capture_when_disabled() {
        let mut enable_mouse_seq = Vec::new();
        execute!(&mut enable_mouse_seq, EnableMouseCapture).expect("encode EnableMouseCapture");
        let mut disable_mouse_seq = Vec::new();
        execute!(&mut disable_mouse_seq, DisableMouseCapture).expect("encode DisableMouseCapture");

        let mut entered_without_mouse = Vec::new();
        enter_screen(&mut entered_without_mouse, false, false).expect("enter_screen without mouse");
        assert!(
            !entered_without_mouse
                .windows(enable_mouse_seq.len())
                .any(|w| w == enable_mouse_seq.as_slice()),
            "enter_screen with mouse_capture=false must omit EnableMouseCapture"
        );

        let mut entered_with_mouse = Vec::new();
        enter_screen(&mut entered_with_mouse, true, false).expect("enter_screen with mouse");
        assert!(
            entered_with_mouse
                .windows(enable_mouse_seq.len())
                .any(|w| w == enable_mouse_seq.as_slice()),
            "enter_screen with mouse_capture=true must emit EnableMouseCapture"
        );

        let mut left_without_mouse = Vec::new();
        leave_screen(&mut left_without_mouse, false, false).expect("leave_screen without mouse");
        assert!(
            !left_without_mouse
                .windows(disable_mouse_seq.len())
                .any(|w| w == disable_mouse_seq.as_slice()),
            "leave_screen with mouse_capture=false must omit DisableMouseCapture"
        );

        let mut left_with_mouse = Vec::new();
        leave_screen(&mut left_with_mouse, true, false).expect("leave_screen with mouse");
        assert!(
            left_with_mouse
                .windows(disable_mouse_seq.len())
                .any(|w| w == disable_mouse_seq.as_slice()),
            "leave_screen with mouse_capture=true must emit DisableMouseCapture"
        );
    }

    #[test]
    fn leave_screen_emits_end_synchronized_update_before_leaving_alternate_screen() {
        let mut end_sync_seq = Vec::new();
        execute!(&mut end_sync_seq, EndSynchronizedUpdate).expect("encode EndSynchronizedUpdate");
        let mut leave_alt_seq = Vec::new();
        execute!(&mut leave_alt_seq, LeaveAlternateScreen).expect("encode LeaveAlternateScreen");

        for (mouse_capture, keyboard_enhancement) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut out = Vec::new();
            leave_screen(&mut out, mouse_capture, keyboard_enhancement)
                .expect("leave_screen should succeed");
            let end_sync_pos = out
                .windows(end_sync_seq.len())
                .position(|w| w == end_sync_seq.as_slice())
                .expect("leave_screen must emit EndSynchronizedUpdate");
            let leave_alt_pos = out
                .windows(leave_alt_seq.len())
                .position(|w| w == leave_alt_seq.as_slice())
                .expect("leave_screen must emit LeaveAlternateScreen");
            assert!(
                end_sync_pos < leave_alt_pos,
                "EndSynchronizedUpdate must precede LeaveAlternateScreen"
            );
        }
    }
}
