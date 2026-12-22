//! Terminal lifecycle guard, screen-mode transitions, and external editor launch.

use std::env;
use std::fs;
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, supports_keyboard_enhancement,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use super::EditorOutcome;

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static TERMINAL_MOUSE_CAPTURE: AtomicBool = AtomicBool::new(false);
static TERMINAL_KEYBOARD_ENHANCEMENT: AtomicBool = AtomicBool::new(false);

/// Restores the terminal out of raw mode and the alternate screen if a TUI terminal session is
/// currently active.
///
/// Safe to call from a panic hook in all modes: when no TUI terminal is active (such as headless
/// CLI or ACP mode), this is a no-op that never writes to stdout.
pub fn restore_terminal_on_panic() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let keyboard_enhancement = TERMINAL_KEYBOARD_ENHANCEMENT.load(Ordering::Relaxed);
    let mut stdout = io::stdout();
    _ = disable_raw_mode();
    _ = leave_screen_with(&mut stdout, &TERMINAL_MOUSE_CAPTURE, keyboard_enhancement);
    _ = execute!(&mut stdout, Show);
}

pub(super) struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    keyboard_enhancement: bool,
}

impl TerminalGuard {
    pub(super) fn enter(mouse_capture: bool) -> Result<Self> {
        enable_raw_mode()?;
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        let mut stdout = io::stdout();
        if let Err(err) = enter_screen_with(
            &mut stdout,
            &TERMINAL_MOUSE_CAPTURE,
            mouse_capture,
            keyboard_enhancement,
        ) {
            _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => {
                TERMINAL_KEYBOARD_ENHANCEMENT.store(keyboard_enhancement, Ordering::Relaxed);
                TERMINAL_ACTIVE.store(true, Ordering::Release);
                Ok(Self {
                    terminal,
                    keyboard_enhancement,
                })
            }

            Err(err) => {
                _ = leave_screen_with(
                    &mut io::stdout(),
                    &TERMINAL_MOUSE_CAPTURE,
                    keyboard_enhancement,
                );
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
        if TERMINAL_ACTIVE.swap(false, Ordering::AcqRel) {
            _ = disable_raw_mode();
            _ = leave_screen_with(
                self.terminal.backend_mut(),
                &TERMINAL_MOUSE_CAPTURE,
                self.keyboard_enhancement,
            );
            _ = self.terminal.show_cursor();
        }
    }
}

pub(super) fn set_terminal_mouse_capture(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    enabled: bool,
) -> io::Result<()> {
    set_mouse_capture_with(terminal.backend_mut(), &TERMINAL_MOUSE_CAPTURE, enabled)
}

pub(super) fn suspend_and_resume(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    keyboard_enhancement: bool,
) -> Result<()> {
    suspend_terminal(terminal, keyboard_enhancement)?;
    let stop_res = rustix::process::kill_current_process_group(rustix::process::Signal::TSTP);
    let resume_res = resume_terminal(terminal, keyboard_enhancement);
    resume_res.and_then(|()| stop_res.map_err(Into::into))
}

pub(super) fn suspend_and_edit(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    initial: &str,
    keyboard_enhancement: bool,
) -> Result<EditorOutcome> {
    suspend_terminal(terminal, keyboard_enhancement)?;

    let editor_cmd = resolve_editor_command();
    let edit_result = open_in_external_editor_with(&editor_cmd, initial);

    resume_terminal(terminal, keyboard_enhancement)?;
    Ok(match edit_result {
        Ok(edited) => EditorOutcome::Updated(edited),
        Err(err) => EditorOutcome::Failed(err),
    })
}

pub(super) fn resume_terminal(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    keyboard_enhancement: bool,
) -> Result<()> {
    let enter_err = reenter_screen_with(
        terminal.backend_mut(),
        &TERMINAL_MOUSE_CAPTURE,
        keyboard_enhancement,
    )
    .err();
    let raw_err = enable_raw_mode().err();
    let clear_err = terminal.clear().err();

    if enter_err.is_none() || raw_err.is_none() {
        TERMINAL_ACTIVE.store(true, Ordering::Release);
    }
    if let Some(err) = enter_err.or(raw_err).or(clear_err) {
        return Err(err.into());
    }
    Ok(())
}

fn suspend_terminal(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    keyboard_enhancement: bool,
) -> Result<()> {
    disable_raw_mode()?;
    if let Err(err) = leave_screen_with(
        terminal.backend_mut(),
        &TERMINAL_MOUSE_CAPTURE,
        keyboard_enhancement,
    ) {
        _ = enable_raw_mode();
        return Err(err.into());
    }
    _ = terminal.show_cursor();
    TERMINAL_ACTIVE.store(false, Ordering::Release);
    Ok(())
}

fn set_mouse_capture_with(
    writer: &mut impl io::Write,
    state: &AtomicBool,
    enabled: bool,
) -> io::Result<()> {
    write_mouse_capture(writer, enabled)?;
    state.store(enabled, Ordering::Release);
    Ok(())
}

fn write_mouse_capture(writer: &mut impl io::Write, enabled: bool) -> io::Result<()> {
    if enabled {
        execute!(writer, EnableMouseCapture)
    } else {
        execute!(writer, DisableMouseCapture)
    }
}

fn enter_screen_with(
    writer: &mut impl io::Write,
    state: &AtomicBool,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    enter_screen(writer, mouse_capture, keyboard_enhancement)?;
    state.store(mouse_capture, Ordering::Release);
    Ok(())
}

fn enter_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    execute!(
        writer,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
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

fn reenter_screen_with(
    writer: &mut impl io::Write,
    state: &AtomicBool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    reenter_screen(writer, state.load(Ordering::Acquire), keyboard_enhancement)
}

fn reenter_screen(
    writer: &mut impl io::Write,
    mouse_capture: bool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    execute!(
        writer,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    if mouse_capture {
        execute!(writer, EnableMouseCapture)?;
    }
    if keyboard_enhancement {
        // Pop before pushing so repeated resumes (such as `Ctrl+Z` followed by
        // `SIGCONT`, or external `SIGSTOP` → `SIGCONT`) keep the Kitty keyboard
        // stack depth at 1. Popping an empty stack is a protocol no-op.
        execute!(
            writer,
            PopKeyboardEnhancementFlags,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

fn leave_screen_with(
    writer: &mut impl io::Write,
    state: &AtomicBool,
    keyboard_enhancement: bool,
) -> io::Result<()> {
    leave_screen(writer, state.load(Ordering::Acquire), keyboard_enhancement)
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
    execute!(
        writer,
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen
    )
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
    let parts = parse_editor_command(editor_cmd)?;
    let Some((program, args)) = parts.split_first().filter(|(p, _)| !p.is_empty()) else {
        bail!("editor command is empty");
    };

    let temp = tempfile::Builder::new()
        .prefix("ox-prompt-")
        .suffix(".md")
        .tempfile()
        .context("create temporary prompt file")?;
    fs::write(temp.path(), initial).context("write initial prompt to temporary file")?;

    let status = Command::new(program)
        .args(args)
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

fn parse_editor_command(cmd: &str) -> Result<Vec<String>> {
    enum Quote {
        Single,
        Double,
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<Quote> = None;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(Quote::Single) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(Quote::Double) => match ch {
                '"' => quote = None,
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\')
                    {
                        current.push(chars.next().expect("peeked char"));
                    } else {
                        current.push('\\');
                    }
                }
                _ => current.push(ch),
            },
            None => match ch {
                '\'' => {
                    quote = Some(Quote::Single);
                    in_token = true;
                }
                '"' => {
                    quote = Some(Quote::Double);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }

    if quote.is_some() {
        bail!("unterminated quote in editor command");
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crossterm::event::{
        DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture,
    };
    use crossterm::execute;
    use crossterm::terminal::{EndSynchronizedUpdate, LeaveAlternateScreen};

    use super::{
        enter_screen, enter_screen_with, leave_screen, leave_screen_with,
        open_in_external_editor_with, parse_editor_command, reenter_screen, reenter_screen_with,
        set_mouse_capture_with,
    };

    #[test]
    fn set_mouse_capture_with_updates_state_only_on_write_success() {
        struct FailingWriter;

        impl io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("write failed"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }

        let mut expected_enable = Vec::new();
        execute!(&mut expected_enable, EnableMouseCapture).expect("encode EnableMouseCapture");
        let mut expected_disable = Vec::new();
        execute!(&mut expected_disable, DisableMouseCapture).expect("encode DisableMouseCapture");

        let state = AtomicBool::new(false);
        let mut out = Vec::new();

        set_mouse_capture_with(&mut out, &state, true).expect("enable should succeed");
        assert_eq!(out, expected_enable);
        assert!(state.load(Ordering::Acquire));

        let err = set_mouse_capture_with(&mut FailingWriter, &state, false)
            .expect_err("failing disable write must return error");
        assert!(err.to_string().contains("write failed"));
        assert!(
            state.load(Ordering::Acquire),
            "failed disable must leave atomic state enabled"
        );

        out.clear();
        set_mouse_capture_with(&mut out, &state, false).expect("disable should succeed");
        assert_eq!(out, expected_disable);
        assert!(!state.load(Ordering::Acquire));

        let err = set_mouse_capture_with(&mut FailingWriter, &state, true)
            .expect_err("failing enable write must return error");
        assert!(err.to_string().contains("write failed"));
        assert!(
            !state.load(Ordering::Acquire),
            "failed enable must leave atomic state disabled"
        );
    }

    #[test]
    fn terminal_mouse_capture_lifecycle_shares_atomic_state_across_suspend_resume_and_leave() {
        let mut enable_mouse_seq = Vec::new();
        execute!(&mut enable_mouse_seq, EnableMouseCapture).expect("encode EnableMouseCapture");
        let mut disable_mouse_seq = Vec::new();
        execute!(&mut disable_mouse_seq, DisableMouseCapture).expect("encode DisableMouseCapture");
        let has_seq = |buf: &[u8], seq: &[u8]| buf.windows(seq.len()).any(|w| w == seq);

        let state = AtomicBool::new(false);

        let mut entered = Vec::new();
        enter_screen_with(&mut entered, &state, true, false).expect("enter_screen_with");
        assert!(state.load(Ordering::Acquire));
        assert!(
            has_seq(&entered, &enable_mouse_seq),
            "enter_screen_with(mouse_capture=true) must emit EnableMouseCapture"
        );

        let mut disabled = Vec::new();
        set_mouse_capture_with(&mut disabled, &state, false).expect("disable mouse capture");
        assert!(!state.load(Ordering::Acquire));
        assert_eq!(disabled, disable_mouse_seq);

        let mut suspended = Vec::new();
        leave_screen_with(&mut suspended, &state, false).expect("leave_screen_with while disabled");
        assert!(
            !has_seq(&suspended, &disable_mouse_seq),
            "leave_screen_with must omit DisableMouseCapture after runtime disable"
        );

        let mut resumed = Vec::new();
        reenter_screen_with(&mut resumed, &state, false)
            .expect("reenter_screen_with while disabled");
        assert!(
            !has_seq(&resumed, &enable_mouse_seq),
            "reenter_screen_with must omit EnableMouseCapture while runtime capture is disabled"
        );

        let mut reenabled = Vec::new();
        set_mouse_capture_with(&mut reenabled, &state, true).expect("re-enable mouse capture");
        assert!(state.load(Ordering::Acquire));
        assert_eq!(reenabled, enable_mouse_seq);

        let mut left = Vec::new();
        leave_screen_with(&mut left, &state, false).expect("leave_screen_with after re-enable");
        assert!(
            has_seq(&left, &disable_mouse_seq),
            "leave_screen_with must emit DisableMouseCapture after runtime re-enable"
        );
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

    #[test]
    fn enter_reenter_and_leave_screen_toggle_focus_change_events() {
        let mut enable_focus_seq = Vec::new();
        execute!(&mut enable_focus_seq, EnableFocusChange).expect("encode EnableFocusChange");
        let mut disable_focus_seq = Vec::new();
        execute!(&mut disable_focus_seq, DisableFocusChange).expect("encode DisableFocusChange");

        let mut entered = Vec::new();
        enter_screen(&mut entered, false, false).expect("enter_screen should succeed");
        assert!(
            entered
                .windows(enable_focus_seq.len())
                .any(|w| w == enable_focus_seq.as_slice()),
            "enter_screen must emit EnableFocusChange"
        );

        let mut reentered = Vec::new();
        reenter_screen(&mut reentered, false, false).expect("reenter_screen should succeed");
        assert!(
            reentered
                .windows(enable_focus_seq.len())
                .any(|w| w == enable_focus_seq.as_slice()),
            "reenter_screen must emit EnableFocusChange"
        );

        let mut left = Vec::new();
        leave_screen(&mut left, false, false).expect("leave_screen should succeed");
        assert!(
            left.windows(disable_focus_seq.len())
                .any(|w| w == disable_focus_seq.as_slice()),
            "leave_screen must emit DisableFocusChange"
        );
    }

    #[test]
    fn open_in_external_editor_with_round_trips_strips_newline_and_reports_errors() {
        let edited = open_in_external_editor_with("sh tests/fixtures/mock_editor.sh lf", "draft")
            .expect("LF editor round-trip should succeed");
        assert_eq!(edited, "draft updated");

        let edited_crlf = open_in_external_editor_with("sh tests/fixtures/mock_editor.sh crlf", "")
            .expect("CRLF editor round-trip should succeed");
        assert_eq!(edited_crlf, "hello");

        let err = open_in_external_editor_with("false", "draft")
            .expect_err("non-zero editor exit should error");
        assert!(err.to_string().contains("exited with status"));

        for empty_cmd in ["   ", r#""""#, "''"] {
            let empty_err = open_in_external_editor_with(empty_cmd, "draft")
                .expect_err("empty command should error");
            assert!(
                empty_err.to_string().contains("empty"),
                "expected empty error for {empty_cmd:?}, got: {empty_err}"
            );
        }
    }

    #[test]
    fn parse_editor_command_supports_quoted_paths_escapes_and_rejects_unterminated() {
        assert_eq!(
            parse_editor_command(
                r#""/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code" --wait"#
            )
            .expect("double-quoted path"),
            vec![
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
                "--wait",
            ]
        );
        assert_eq!(
            parse_editor_command("'/Users/me/My Editors/edit.sh' --flag 'a b'")
                .expect("single-quoted path"),
            vec!["/Users/me/My Editors/edit.sh", "--flag", "a b"]
        );
        assert_eq!(
            parse_editor_command(r"vim\ editor -u NONE").expect("backslash-escaped space"),
            vec!["vim editor", "-u", "NONE"]
        );
        assert_eq!(
            parse_editor_command("   ").expect("whitespace"),
            Vec::<String>::new()
        );
        assert!(
            parse_editor_command(r#""/path/with/space"#)
                .expect_err("unterminated double quote must error")
                .to_string()
                .contains("unterminated quote")
        );
        assert!(
            parse_editor_command("'/path/with/space")
                .expect_err("unterminated single quote must error")
                .to_string()
                .contains("unterminated quote")
        );
    }
}
