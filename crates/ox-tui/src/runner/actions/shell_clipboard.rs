use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Result;
use ox_core::agent::CancellationToken;
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use crate::app::{App, CodeBlockId};
#[cfg(test)]
use crate::clipboard::copy_osc52;
use crate::clipboard::{ClipboardContent, copy_to_clipboard, read_clipboard};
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
        command,
        inject,
    );
}

fn spawn_shell_command(
    app: &App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    cancel: CancellationToken,
    command: String,
    inject: bool,
) {
    let cwd = app.cwd().map(ToOwned::to_owned);
    let tx = tx.clone();
    tokio::spawn(async move {
        let (output, exit_code) =
            run_local_shell_command_with_cancel(&command, cwd.as_deref(), cancel).await;
        _ = tx.send(BackgroundEvent::ShellCommand(ShellCommandOutcome {
            command,
            output,
            exit_code,
            inject,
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

pub(super) fn copy_and_report(app: &mut App, text: &str, copied_block: Option<CodeBlockId>) {
    copy_and_report_with(
        app,
        &mut io::stdout(),
        text,
        copied_block,
        copy_to_clipboard,
    );
}

#[cfg(test)]
pub(in crate::runner) fn copy_and_report_to<W: io::Write>(
    app: &mut App,
    writer: &mut W,
    text: &str,
    copied_block: Option<CodeBlockId>,
) {
    copy_and_report_with(app, writer, text, copied_block, copy_osc52);
}

fn copy_and_report_with<W: io::Write>(
    app: &mut App,
    writer: &mut W,
    text: &str,
    copied_block: Option<CodeBlockId>,
    copy_fn: impl FnOnce(&mut W, &str) -> io::Result<crate::clipboard::CopySummary>,
) {
    let (severity, msg) = match copy_fn(writer, text) {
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
