use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use ox_core::agent::CancellationToken;
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ox_sys::sync::lock_unpoisoned;
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use crate::app::{App, CodeBlockId};
use crate::clipboard::{
    ClipboardContent, CopySummary, copy_to_clipboard, is_ssh_session, read_clipboard,
    write_local_clipboard,
};
use crate::diff::{DiffScope, load_diff_snapshot};
use crate::notices::{Notice, NoticeSeverity};
use crate::runner::{
    BackgroundEvent, ClipboardPasteOutcome, DiffRefreshOutcome, DoctorRunOutcome, LoopContext,
    RunnerHost, ShellCommandOutcome,
};
use crate::transcript::text_line_and_byte_counts;

pub(in crate::runner) const MAX_SHELL_OUTPUT_BYTES: usize = 64 * 1024;
const CLIPBOARD_NOTICE_TTL: Duration = Duration::from_secs(4);
const CLIPBOARD_COPY_NOTICE_KEY: &str = "clipboard.copy";

static CLIPBOARD_WRITE_GEN: AtomicU64 = AtomicU64::new(0);
static CLIPBOARD_WRITE_LOCK: Mutex<()> = Mutex::new(());

pub(in crate::runner) fn spawn_diff_refresh(
    app: &App,
    scope: DiffScope,
    generation: u64,
    manual: bool,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    let cwd = app
        .cwd()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = match cwd {
            Some(dir) => load_diff_snapshot(&dir, scope).await,
            None => Err("working directory is unavailable".to_owned()),
        };
        _ = tx.send(BackgroundEvent::DiffRefresh(DiffRefreshOutcome {
            generation,
            manual,
            result,
        }));
    });
}

pub(super) fn handle_run_shell_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    command: String,
    inject: bool,
) {
    spawn_shell_command(
        ctx.app,
        &ctx.state.background_tx,
        ctx.state.shell_cancel.child_token(),
        ctx.state.session_generation,
        command,
        inject,
    );
}

fn spawn_shell_command(
    app: &App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    cancel: CancellationToken,
    session_generation: u64,
    command: String,
    inject: bool,
) {
    let cwd = app.cwd().map(ToOwned::to_owned);
    let tx = tx.clone();
    tokio::spawn(async move {
        let (output, exit_code) =
            run_local_shell_command_with_cancel(&command, cwd.as_deref(), cancel.clone()).await;
        if cancel.is_cancelled() {
            return;
        }
        _ = tx.send(BackgroundEvent::ShellCommand(ShellCommandOutcome {
            command,
            output,
            exit_code,
            inject,
            session_generation,
        }));
    });
}

#[cfg(test)]
pub(in crate::runner) async fn run_local_shell_command(
    command: &str,
    cwd: Option<&str>,
) -> (String, Option<i32>) {
    let cancel = CancellationToken::new();
    run_local_shell_command_with_cancel(command, cwd, cancel).await
}

pub(in crate::runner) async fn run_local_shell_command_with_cancel(
    command: &str,
    cwd: Option<&str>,
    cancel: CancellationToken,
) -> (String, Option<i32>) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = match ProcessGroupChild::spawn(&mut cmd) {
        Ok(child) => child,
        Err(err) => return (format!("failed to execute shell command: {err}"), None),
    };
    // Retain 4 extra bytes past the 64 KiB cap so a trailing multi-byte UTF-8 sequence is not
    // split before `floor_char_boundary` trims the combined output.
    match child
        .wait_with_bounded_output(None, None, Some(&cancel), MAX_SHELL_OUTPUT_BYTES + 4)
        .await
    {
        Ok(ProcessOutput::Completed(output)) => (
            format_shell_output(&output.stdout, &output.stderr),
            output.status.code(),
        ),
        Ok(ProcessOutput::Cancelled | ProcessOutput::TimedOut) => ("[cancelled]".to_owned(), None),
        Err(err) => (format!("failed to execute shell command: {err}"), None),
    }
}

pub(in crate::runner) fn format_shell_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = Vec::with_capacity(stdout.len() + stderr.len());
    combined.extend_from_slice(stdout);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(stderr);
    }
    let decoded = String::from_utf8_lossy(&combined);
    let truncated = decoded.len() > MAX_SHELL_OUTPUT_BYTES;
    let slice = if truncated {
        &decoded[..decoded.floor_char_boundary(MAX_SHELL_OUTPUT_BYTES)]
    } else {
        decoded.as_ref()
    };
    let mut text = slice.trim_end().to_owned();
    if truncated {
        text.push_str("\n... [output truncated at 64 KiB]");
    }
    text
}

pub(in crate::runner) fn copy_to_system_clipboard(text: &str) -> io::Result<CopySummary> {
    let summary = copy_to_clipboard(&mut io::stdout(), text)?;
    if !is_ssh_session() {
        let generation = CLIPBOARD_WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        let owned = text.to_owned();
        _ = tokio::task::spawn_blocking(move || {
            write_local_clipboard_if_current(
                &CLIPBOARD_WRITE_GEN,
                &CLIPBOARD_WRITE_LOCK,
                generation,
                || write_local_clipboard(&owned),
            );
        });
    }
    Ok(summary)
}

pub(super) fn handle_copy_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    text: &str,
    copied_block: Option<CodeBlockId>,
) {
    let result = ctx.host.copy_to_clipboard(text);
    report_copy_result(ctx.app, result, copied_block);
}

#[cfg(test)]
pub(in crate::runner) fn copy_and_report_to<W: io::Write>(
    app: &mut App,
    writer: &mut W,
    text: &str,
    copied_block: Option<CodeBlockId>,
) {
    report_copy_result(app, copy_to_clipboard(writer, text), copied_block);
}

fn report_copy_result(
    app: &mut App,
    result: io::Result<CopySummary>,
    copied_block: Option<CodeBlockId>,
) {
    let (severity, msg) = match result {
        Ok(summary) => {
            if let Some(block) = copied_block {
                app.mark_code_block_copied(block);
            }
            let line_word = crate::pluralize(summary.lines, "line", "lines");
            let mut msg = format!(
                "Copied {} {line_word} ({} bytes) to clipboard",
                summary.lines, summary.bytes
            );
            let severity = if summary.exceeds_limit {
                msg.push_str(" (large payload may be truncated by terminal)");
                NoticeSeverity::Warn
            } else {
                NoticeSeverity::Info
            };
            (severity, msg)
        }

        Err(err) => (
            NoticeSeverity::Error,
            format!("failed to copy to clipboard: {err}"),
        ),
    };

    app.notify_active_surface(
        Notice::new(CLIPBOARD_COPY_NOTICE_KEY, severity, msg)
            .with_default_action_hint()
            .queued_for(CLIPBOARD_NOTICE_TTL),
    );
}

// Serialize local clipboard writes and drop superseded ones so a slower PowerShell write for an
// earlier copy cannot overwrite a newer fast copy.
fn write_local_clipboard_if_current(
    current_gen: &AtomicU64,
    lock: &Mutex<()>,
    generation: u64,
    write: impl FnOnce(),
) -> bool {
    let _guard = lock_unpoisoned(lock);
    if current_gen.load(Ordering::Acquire) != generation {
        return false;
    }
    write();
    true
}

pub(super) fn spawn_clipboard_paste(tx: &mpsc::UnboundedSender<BackgroundEvent>) {
    spawn_clipboard_paste_with(tx, read_clipboard);
}

pub(in crate::runner) fn spawn_clipboard_paste_with<F>(
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    read_fn: F,
) where
    F: FnOnce() -> Result<ClipboardContent> + Send + 'static,
{
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = match tokio::task::spawn_blocking(read_fn).await {
            Ok(Ok(content)) => Ok(content),
            Ok(Err(err)) => Err(format!("{err:#}")),
            Err(err) => Err(err.to_string()),
        };
        _ = tx.send(BackgroundEvent::ClipboardPaste(outcome));
    });
}

pub(in crate::runner) fn apply_clipboard_paste_outcome(
    app: &mut App,
    outcome: ClipboardPasteOutcome,
) {
    let side_focused = app.is_side_chat_focused();
    match outcome {
        Ok(ClipboardContent::Image { media_type, bytes }) => {
            if side_focused {
                app.push_side_system_message("Side chat does not support image attachments.");
            } else {
                app.attach_bytes(&bytes, media_type, None);
            }
        }

        Ok(ClipboardContent::Text(text)) => {
            app.handle_paste(text);
        }

        Err(err) => {
            let msg = format!("clipboard paste failed: {err}");
            if side_focused {
                app.push_side_system_message(msg);
            } else {
                app.push_system_message(msg);
            }
        }
    }
}

pub(in crate::runner) fn write_file_and_report(app: &mut App, path: &Path, content: &str) {
    match ox_sys::fs::atomic_write_private(path, content) {
        Ok(()) => {
            let (lines, bytes) = text_line_and_byte_counts(content);
            let line_word = crate::pluralize(lines, "line", "lines");
            app.push_system_message(format!(
                "Exported {lines} {line_word} ({bytes} bytes) to {}",
                path.display()
            ));
        }

        Err(err) => {
            app.push_system_message(format!("failed to write {}: {err}", path.display()));
        }
    }
}

pub(super) fn handle_run_doctor<B, H>(ctx: &mut LoopContext<'_, B, H>, generation: u64)
where
    B: Backend,
    H: RunnerHost<B>,
{
    let Some(runner) = ctx.host.doctor_runner() else {
        ctx.app.apply_doctor_unavailable(generation);
        return;
    };
    let tx = ctx.state.background_tx.clone();
    tokio::spawn(async move {
        let result = runner.run().await;
        _ = tx.send(BackgroundEvent::Doctor(DoctorRunOutcome {
            generation,
            result,
        }));
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;

    use super::write_local_clipboard_if_current;

    #[test]
    fn write_local_clipboard_if_current_runs_current_and_skips_superseded() {
        let current_gen = AtomicU64::new(2);
        let lock = Mutex::new(());
        let mut written = Vec::new();

        let ran_current = write_local_clipboard_if_current(&current_gen, &lock, 2, || {
            written.push("current");
        });
        let ran_stale = write_local_clipboard_if_current(&current_gen, &lock, 1, || {
            written.push("stale");
        });

        assert!(ran_current);
        assert!(!ran_stale);
        assert_eq!(written, vec!["current"]);
    }

    #[test]
    fn write_local_clipboard_if_current_drops_waiter_superseded_while_locked() {
        let current_gen = Arc::new(AtomicU64::new(1));
        let lock = Arc::new(Mutex::new(()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let gen_holder = Arc::clone(&current_gen);
        let lock_holder = Arc::clone(&lock);
        let holder = thread::spawn(move || {
            write_local_clipboard_if_current(&gen_holder, &lock_holder, 1, || {
                entered_tx.send(()).expect("signal holder entered");
                release_rx.recv().expect("wait for release");
            })
        });

        entered_rx.recv().expect("holder acquired lock");

        current_gen.store(2, Ordering::Release);
        let gen_stale = Arc::clone(&current_gen);
        let lock_stale = Arc::clone(&lock);
        let (waiter_ready_tx, waiter_ready_rx) = mpsc::channel();
        let stale_ran_body = Arc::new(AtomicU64::new(0));
        let stale_ran_body_clone = Arc::clone(&stale_ran_body);
        let waiter = thread::spawn(move || {
            waiter_ready_tx.send(()).expect("signal waiter entering");
            write_local_clipboard_if_current(&gen_stale, &lock_stale, 2, || {
                stale_ran_body_clone.fetch_add(1, Ordering::Relaxed);
            })
        });

        waiter_ready_rx
            .recv()
            .expect("waiter entered before superseding generation");
        thread::yield_now();
        current_gen.store(3, Ordering::Release);
        release_tx.send(()).expect("release holder");

        assert!(holder.join().expect("holder thread"));
        assert!(!waiter.join().expect("waiter thread"));
        assert_eq!(stale_ran_body.load(Ordering::Relaxed), 0);
    }
}
